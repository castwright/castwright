// SPDX-License-Identifier: AGPL-3.0-or-later
//! Automatic scene switching (#415), ported from the bench's `obs-sceneswitch`: the scope arm
//! seen by the overhead camera, and window focus reported by a KWin script.
//!
//! **The arm.** Each look is the watched source's latest frame at [`LOOK`] (160×90), RGB.
//! [`measure`] gives the share of the mat rectangle that's white-ish (the scope head and boom)
//! and the share that's still mat blue. Where on the mat the arm lands, and what's under it,
//! don't matter. Reference pictures saved for the arm `in` and `parked` give the [`Limits`];
//! [`classify`] calls each look `in`, `parked` or unsure, and the [`Decider`] turns `hold`
//! agreeing looks in a row into one change of position. On a change:
//!
//! ```text
//! arm swung in   and the overhead scene is on program  → scope scene
//! arm parked     and the scope scene is on program     → overhead scene
//! ```
//!
//! Anything else on program is left alone, so a scene picked by hand is never fought. A
//! picture that hasn't changed for [`STALE`] looks counts as frozen: unsure until it moves.
//!
//! **The first reading.** After start and after the references change, the first settled
//! position is applied once even though it isn't a change (#617): parked while scope is on
//! program → overhead, in while overhead is on program → scope. Only between those two
//! scenes, so any other scene on program isn't fought. Otherwise whatever camera the engine
//! started on would win until the arm moved.
//!
//! After the watched source drops out or freezes, the first reading is guarded: it may only
//! correct a camera scene the auto switch put on itself, still on program as it was when the
//! picture went. A camera picked by hand stays until the arm actually moves — the Mevo drops
//! at random on Wi-Fi, and a blip mustn't undo the operator.
//!
//! **Focus.** [`Focus`] turns window activations into at most one target per change of app:
//! an app in `apps` → its scene, the HUD → whichever camera scene the arm says, anything else
//! → nothing.
//!
//! References are PNGs under `<state>/auto-switch/refs/{in,parked}/`
//! (`CASTWRIGHT_AUTO_SWITCH_DIR` overrides `<state>/auto-switch`), measured again at each
//! load with the config's mat, so moving the mat rectangle needs no new calibration.
//! `obs-sceneswitch`'s own references can be copied in as they are.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use castwright_core::Config;
use castwright_core::auto_switch::AutoSwitchConfig;
use castwright_core::model::Id;
use castwright_core::switch_rules::{Rule, Target, TransitionSpec, When, rules_for, transition_to};
use serde_json::{Value, json};
use tracing::{debug, info};

/// The size every look is measured at.
pub const LOOK: (u32, u32) = (160, 90);
/// What a look is reduced to before comparing it with the last one (greyscale).
const REDUCED: (u32, u32) = (64, 36);
/// Identical looks in a row before the picture counts as frozen.
pub const STALE: u32 = 30;
/// The two positions' references must differ by at least this much white to be told apart.
const MIN_GAP: f64 = 0.05;

/// Where the arm is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arm {
    In,
    Parked,
}

impl Arm {
    pub fn as_str(self) -> &'static str {
        match self {
            Arm::In => "in",
            Arm::Parked => "parked",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "in" => Some(Arm::In),
            "parked" => Some(Arm::Parked),
            _ => None,
        }
    }
}

/// One pixel as PIL's `HSV` mode has it: hue, saturation and value, each 0–255.
fn hsv(r: u8, g: u8, b: u8) -> (u8, u8, u8) {
    let maxc = r.max(g).max(b);
    let minc = r.min(g).min(b);
    if maxc == minc {
        return (0, 0, maxc);
    }
    let cr = f32::from(maxc - minc);
    let s = cr / f32::from(maxc);
    let rc = f32::from(maxc - r) / cr;
    let gc = f32::from(maxc - g) / cr;
    let bc = f32::from(maxc - b) / cr;
    let h = if r == maxc {
        bc - gc
    } else if g == maxc {
        2.0 + rc - bc
    } else {
        4.0 + gc - rc
    };
    let h = (f64::from(h) / 6.0 + 1.0) % 1.0;
    let clip = |v: f64| (v as i32).clamp(0, 255) as u8;
    (clip(h * 255.0), clip(f64::from(s) * 255.0), maxc)
}

/// `(white, blue)`: the share of the mat area that's white-ish, and the share that's mat
/// blue. `rgb` is `width`×`height`, tightly packed; `mat` is left, top, right, bottom as
/// fractions of the frame.
pub fn measure(rgb: &[u8], width: u32, height: u32, mat: [f64; 4]) -> (f64, f64) {
    let (w, h) = (f64::from(width), f64::from(height));
    let x0 = (mat[0] * w) as usize;
    let y0 = (mat[1] * h) as usize;
    let x1 = ((mat[2] * w) as usize).min(width as usize);
    let y1 = ((mat[3] * h) as usize).min(height as usize);
    let (mut white, mut blue, mut n) = (0u32, 0u32, 0u32);
    for y in y0..y1 {
        for x in x0..x1 {
            let i = (y * width as usize + x) * 3;
            let Some(px) = rgb.get(i..i + 3) else {
                continue;
            };
            n += 1;
            let (hue, sat, val) = hsv(px[0], px[1], px[2]);
            if sat < 60 && val > 150 {
                white += 1;
            } else if (130..=165).contains(&hue) && sat > 110 && val > 90 {
                blue += 1;
            }
        }
    }
    if n == 0 {
        return (0.0, 0.0);
    }
    (
        f64::from(white) / f64::from(n),
        f64::from(blue) / f64::from(n),
    )
}

/// The measures of each position's references.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Marks {
    pub arm_in: Vec<(f64, f64)>,
    pub parked: Vec<(f64, f64)>,
}

/// Where the arm counts as in, and as parked.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Limits {
    /// White at or above which the arm is in.
    pub in_white: f64,
    /// White at or below which it's parked…
    pub parked_white: f64,
    /// …with at least this much blue showing.
    pub blue_floor: f64,
}

/// The limits the references give, or `None` until both positions have references that
/// can be told apart.
pub fn limits(marks: &Marks) -> Option<Limits> {
    if marks.arm_in.is_empty() || marks.parked.is_empty() {
        return None;
    }
    let w_in = marks
        .arm_in
        .iter()
        .map(|m| m.0)
        .fold(f64::INFINITY, f64::min);
    let w_parked = marks
        .parked
        .iter()
        .map(|m| m.0)
        .fold(f64::NEG_INFINITY, f64::max);
    let gap = w_in - w_parked;
    if gap < MIN_GAP {
        return None;
    }
    let blue_floor = 0.5
        * marks
            .parked
            .iter()
            .map(|m| m.1)
            .fold(f64::INFINITY, f64::min);
    Some(Limits {
        in_white: w_parked + 0.6 * gap,
        parked_white: w_parked + 0.4 * gap,
        blue_floor,
    })
}

/// In: enough white over the mat. Parked: little white *and* the mat still showing, so
/// someone leaning over the bench (no white, no blue) stays unsure.
pub fn classify(white: f64, blue: f64, lim: Option<&Limits>) -> Option<Arm> {
    let lim = lim?;
    if white >= lim.in_white {
        return Some(Arm::In);
    }
    if white <= lim.parked_white && blue >= lim.blue_floor {
        return Some(Arm::Parked);
    }
    None
}

/// A position the [`Decider`] settled on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settled {
    /// The first sure position since start or a [`Decider::restart`], the same as the last
    /// one it was sure of (or there wasn't one).
    First(Arm),
    /// The arm moved.
    Change(Arm),
}

/// Turns a stream of looks into at most one decision per real change of position.
#[derive(Debug, Clone)]
pub struct Decider {
    hold: u32,
    /// See [`AutoSwitchConfig::steady`].
    steady: f64,
    /// The last position it was sure of.
    pub position: Option<Arm>,
    /// No position settled since start or the last restart.
    fresh: bool,
    candidate: Option<Arm>,
    count: u32,
    /// The white of the candidate's latest looks, up to `hold` of them.
    whites: std::collections::VecDeque<f64>,
    /// The candidate had `hold` looks but they weren't steady: logged once per candidate.
    pub wobbled: bool,
}

impl Decider {
    pub fn new(hold: u32) -> Self {
        Self::steady(hold, castwright_core::auto_switch::DEFAULT_STEADY)
    }

    /// With the steadiness check at `steady` (see [`AutoSwitchConfig::steady`]).
    pub fn steady(hold: u32, steady: f64) -> Self {
        Self {
            hold: hold.max(1),
            steady,
            position: None,
            fresh: true,
            candidate: None,
            count: 0,
            whites: Default::default(),
            wobbled: false,
        }
    }

    /// Whether the looks in `whites` agree on how much white: after the oldest (the arm may
    /// still have been on its way), they spread by at most `steady`. Fewer than three always do.
    fn is_steady(whites: &std::collections::VecDeque<f64>, steady: f64) -> bool {
        if whites.len() < 3 {
            return true;
        }
        let rest = whites.iter().skip(1).copied();
        let (lo, hi) = rest.fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), w| {
            (lo.min(w), hi.max(w))
        });
        hi - lo <= steady
    }

    /// Whether no position has settled since start or the last restart.
    pub fn fresh(&self) -> bool {
        self.fresh
    }

    /// The next settled position is reported even if it's the last one: after the watched
    /// picture dropped out or froze, nobody knows what the arm did meanwhile.
    pub fn restart(&mut self) {
        self.fresh = true;
        self.drop_candidate();
    }

    fn drop_candidate(&mut self) {
        self.candidate = None;
        self.count = 0;
        self.whites.clear();
        self.wobbled = false;
    }

    /// The new position on a confirmed change, else `None`. The first sure position sets
    /// the baseline; it isn't a change.
    pub fn feed(&mut self, seen: Option<Arm>) -> Option<Arm> {
        match self.settle(seen) {
            Some(Settled::Change(arm)) => Some(arm),
            _ => None,
        }
    }

    /// Like [`Decider::feed`], but also reports the first settled position: `hold` agreeing
    /// looks after start or a restart, whatever the position was before. A first position
    /// that differs from the last known one is a change.
    pub fn settle(&mut self, seen: Option<Arm>) -> Option<Settled> {
        self.settle_look(seen, None)
    }

    /// Like [`Decider::settle`], with the look's white share for the steadiness check: a
    /// candidate with `hold` looks still waits while they wobble (#634).
    pub fn settle_look(&mut self, seen: Option<Arm>, white: Option<f64>) -> Option<Settled> {
        let known = if self.fresh { None } else { self.position };
        let Some(seen) = seen.filter(|s| Some(*s) != known) else {
            self.drop_candidate();
            return None;
        };
        if Some(seen) == self.candidate {
            self.count += 1;
        } else {
            self.drop_candidate();
            self.candidate = Some(seen);
            self.count = 1;
        }
        if let Some(w) = white {
            self.whites.push_back(w);
            while self.whites.len() > self.hold as usize {
                self.whites.pop_front();
            }
        }
        if self.count < self.hold {
            return None;
        }
        if !Self::is_steady(&self.whites, self.steady) {
            self.wobbled = true;
            return None;
        }
        let before = self.position.replace(seen);
        let fresh = std::mem::replace(&mut self.fresh, false);
        self.drop_candidate();
        Some(match before {
            Some(b) if b != seen => Settled::Change(seen),
            _ if fresh => Settled::First(seen),
            _ => Settled::Change(seen),
        })
    }
}

/// Turns window activations into one change of app at a time: the app's names (lower case)
/// when a different app got focus, else nothing.
#[derive(Debug, Clone, Default)]
pub struct Focus {
    /// The app that had focus last time.
    last: Option<String>,
}

impl Focus {
    pub fn new() -> Self {
        Self::default()
    }

    /// KWin's `resourceClass` and `desktopFileName` for the window that got focus.
    pub fn feed(&mut self, resource_class: &str, desktop_file: &str) -> Option<Vec<String>> {
        let names: Vec<String> = [resource_class, desktop_file]
            .into_iter()
            .filter(|n| !n.is_empty())
            .map(str::to_lowercase)
            .collect();
        let app = names.first()?;
        if self.last.as_ref() == Some(app) {
            return None; // another window of the same app: not a change of focus
        }
        self.last = Some(app.clone());
        Some(names)
    }
}

/// A look reduced to [`REDUCED`] greyscale: small enough to compare, blurred enough to ignore
/// noise.
fn reduce(rgb: &[u8], width: u32, height: u32) -> Vec<u8> {
    let Some(img) = image::RgbImage::from_raw(width, height, rgb.to_vec()) else {
        return Vec::new();
    };
    let grey = image::DynamicImage::ImageRgb8(img).into_luma8();
    image::imageops::resize(
        &grey,
        REDUCED.0,
        REDUCED.1,
        image::imageops::FilterType::Triangle,
    )
    .into_raw()
}

/// The reference pictures, one folder per position.
#[derive(Debug, Clone)]
pub struct Refs {
    dir: PathBuf,
}

impl Refs {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// `CASTWRIGHT_AUTO_SWITCH_DIR`, else `auto-switch` in the state folder.
    pub fn default_dir() -> Option<PathBuf> {
        std::env::var_os("CASTWRIGHT_AUTO_SWITCH_DIR")
            .map(PathBuf::from)
            .or_else(|| castwright_core::paths::state_dir().map(|d| d.join("auto-switch")))
    }

    fn folder(&self, arm: Arm) -> PathBuf {
        self.dir.join("refs").join(arm.as_str())
    }

    fn files(&self, arm: Arm) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = std::fs::read_dir(self.folder(arm))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("png")))
            .collect();
        out.sort();
        out
    }

    /// Saves a [`LOOK`]-sized RGB look as a reference for `arm`; returns its path.
    pub fn save(&self, arm: Arm, rgb: &[u8]) -> Result<PathBuf, String> {
        let img = image::RgbImage::from_raw(LOOK.0, LOOK.1, rgb.to_vec())
            .ok_or("the look isn't 160x90 RGB")?;
        let dir = self.folder(arm);
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let path = dir.join(format!("{ms}.png"));
        img.save(&path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(path)
    }

    /// Removes `arm`'s references; returns how many there were.
    pub fn forget(&self, arm: Arm) -> usize {
        self.files(arm)
            .iter()
            .filter(|p| std::fs::remove_file(p).is_ok())
            .count()
    }

    /// Every reference measured with `mat`. Pictures of another size (an `obs-sceneswitch`
    /// reference is 640×360) are scaled to [`LOOK`] first; unreadable ones are skipped.
    pub fn marks(&self, mat: [f64; 4]) -> Marks {
        let read = |arm| -> Vec<(f64, f64)> {
            self.files(arm)
                .iter()
                .filter_map(|p| load_look(p).ok())
                .map(|rgb| measure(&rgb, LOOK.0, LOOK.1, mat))
                .collect()
        };
        Marks {
            arm_in: read(Arm::In),
            parked: read(Arm::Parked),
        }
    }
}

/// A picture file as a [`LOOK`]-sized RGB look.
fn load_look(path: &Path) -> Result<Vec<u8>, String> {
    let img = image::open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?
        .into_rgb8();
    let img = if img.dimensions() == LOOK {
        img
    } else {
        image::imageops::resize(&img, LOOK.0, LOOK.1, image::imageops::FilterType::Triangle)
    };
    Ok(img.into_raw())
}

/// What the switcher needs from the running engine.
pub trait Stage: Send + Sync {
    /// The watched source's latest frame, [`LOOK`]-sized, tightly packed RGB.
    fn look(&self) -> Result<Vec<u8>, String>;
    /// The scene on program.
    fn scene(&self) -> Option<String>;
    /// Switches program to `scene`.
    fn switch(&self, scene: &str, transition: TransitionSpec) -> Result<(), String>;
    /// The config as it stands now: rules and transitions are read from it on each event.
    fn config(&self) -> Config;
    /// Whether `source` is down (stalled, offline or failed); `None` when it isn't known.
    fn source_down(&self, source: &str) -> Option<bool>;
}

/// What a look and the arm watcher keep between looks.
struct Watch {
    decider: Decider,
    /// The arm's last sure position: unlike the decider's, kept when the decider starts over.
    arm: Option<Arm>,
    marks: Marks,
    limits: Option<Limits>,
    last: Option<Vec<u8>>,
    same: u32,
    /// Why the decider is fresh, for the log: "after start" and the like.
    after: String,
    /// Set when the decider was started over after a drop-out or freeze: the scene on
    /// program then. Its first reading may only correct that scene, and only if it's still
    /// [`Watch::ours`]. `None` after start and after the references change: no guard.
    guard: Option<Option<String>>,
    /// The scene the switcher itself last put on program, until program is seen on any
    /// other scene — then the operator (or something else) has picked one.
    ours: Option<String>,
    /// The last `hold` measured looks, `(white, blue)`: the ones that settled a
    /// position, for the log.
    looks: std::collections::VecDeque<(f64, f64)>,
}

impl Watch {
    /// Starts the decider over (see [`Decider::restart`]) unless it's fresh already, so the
    /// reason given is the first one. `program` is the scene on program now, for the guard.
    fn refresh(&mut self, after: impl Into<String>, program: Option<String>) {
        if !self.decider.fresh() {
            self.decider.restart();
            self.after = after.into();
            self.guard = Some(program);
        }
    }

    /// Program as seen at a look: anything but the scene the switcher put on means it's no
    /// longer the switcher's.
    fn see_program(&mut self, program: Option<&str>) {
        if self.ours.as_deref() != program {
            self.ours = None;
        }
    }

    /// The looks behind a settled position and the limits they were held to, for the log.
    fn evidence(&self) -> String {
        let looks: Vec<String> = self
            .looks
            .iter()
            .map(|(w, b)| format!("{w:.3}/{b:.3}"))
            .collect();
        let limits = self.limits.map_or_else(String::new, |l| {
            format!(
                "; in at white ≥ {:.3}, parked at white ≤ {:.3} with blue ≥ {:.3}",
                l.in_white, l.parked_white, l.blue_floor
            )
        });
        format!("looks white/blue {}{limits}", looks.join(" "))
    }
}

/// The current visit to a scene, for `after` and `source-lost`.
struct Visit {
    scene: Option<String>,
    since: Instant,
    /// Rules that already fired this visit: each fires once per visit.
    fired: Vec<Rule>,
    /// When each watched source went down, kept across visits.
    down_since: BTreeMap<String, Instant>,
}

/// Switch rules ([`castwright_core::switch_rules`]) run from three feeds: the arm watcher
/// (`arm-in`, `arm-parked`), window focus (`focus`) and a clock ([`Switcher::poll`]: `after`,
/// `source-lost`). Each event tries the rules of the scene on program, then the show-wide
/// ones; the first that matches switches. One lock keeps two feeds from switching between
/// the other reading the scene and setting it.
pub struct Switcher {
    detector: Option<AutoSwitchConfig>,
    refs: Refs,
    stage: Arc<dyn Stage>,
    watch: Mutex<Watch>,
    focus: Mutex<Focus>,
    visit: Mutex<Visit>,
    switching: Mutex<()>,
}

impl Switcher {
    /// `detector` is `[auto_switch]`: the arm watcher. Without it, the arm rules never fire
    /// and calibrating is refused.
    pub fn new(detector: Option<AutoSwitchConfig>, refs: Refs, stage: Arc<dyn Stage>) -> Self {
        let (marks, hold, steady) = detector.as_ref().map_or(
            (
                Marks::default(),
                1,
                castwright_core::auto_switch::DEFAULT_STEADY,
            ),
            |d| (refs.marks(d.mat), d.hold, d.steady),
        );
        let limits = limits(&marks);
        Self {
            focus: Mutex::new(Focus::new()),
            watch: Mutex::new(Watch {
                decider: Decider::steady(hold, steady),
                arm: None,
                marks,
                limits,
                last: None,
                same: 0,
                after: "after start".into(),
                guard: None,
                ours: None,
                looks: std::collections::VecDeque::new(),
            }),
            visit: Mutex::new(Visit {
                scene: None,
                since: Instant::now(),
                fired: Vec::new(),
                down_since: BTreeMap::new(),
            }),
            switching: Mutex::new(()),
            detector,
            refs,
            stage,
        }
    }

    /// The arm detector, if there is one.
    pub fn detector(&self) -> Option<&AutoSwitchConfig> {
        self.detector.as_ref()
    }

    /// Whether both positions are calibrated and can be told apart.
    pub fn calibrated(&self) -> bool {
        self.watch.lock().unwrap().limits.is_some()
    }

    /// The older `[auto_switch]` HUD target: the camera scene for the arm's last sure
    /// position, overhead until it's sure. `None` without `scope_scene`/`overhead_scene`.
    pub fn camera(&self) -> Option<Id> {
        let d = self.detector.as_ref()?;
        match self.watch.lock().unwrap().arm {
            Some(Arm::In) => d.scope_scene.clone(),
            _ => d.overhead_scene.clone(),
        }
    }

    /// One look: measure, decide, and on a confirmed change fire the arm rules; on the first
    /// settled reading, put program on the matching camera. Returns the change.
    pub fn tick(&self) -> Option<Arm> {
        let d = self.detector.as_ref()?;
        let rgb = match self.stage.look() {
            Ok(rgb) if self.stage.source_down(d.source.as_str()) != Some(true) => rgb,
            _ => {
                let mut w = self.watch.lock().unwrap();
                let program = self.stage.scene();
                w.see_program(program.as_deref());
                w.refresh(format!("after `{}` dropped out", d.source), program);
                w.decider.settle(None);
                return None;
            }
        };
        let (settled, evidence) = {
            let mut w = self.watch.lock().unwrap();
            // Read under the watch lock, so a switch made meanwhile is seen as ours.
            let program = self.stage.scene();
            w.see_program(program.as_deref());
            let small = reduce(&rgb, LOOK.0, LOOK.1);
            w.same = if w.last.as_ref() == Some(&small) {
                w.same + 1
            } else {
                0
            };
            w.last = Some(small);
            if w.same == STALE {
                info!(
                    "auto switch: the picture from `{}` has not changed for {STALE} looks; holding off until it moves",
                    d.source
                );
                w.refresh(
                    format!("after the picture from `{}` froze", d.source),
                    program,
                );
            }
            let settled = if w.same >= STALE {
                w.decider.settle(None)
            } else if w.same > 0 {
                // The same frame again: the camera didn't send a new one. A held frame (a
                // smear that sticks until the next keyframe) isn't more evidence (#634).
                None
            } else {
                let (white, blue) = measure(&rgb, LOOK.0, LOOK.1, d.mat);
                w.looks.push_back((white, blue));
                while w.looks.len() > d.hold.max(1) as usize {
                    w.looks.pop_front();
                }
                let seen = classify(white, blue, w.limits.as_ref());
                let wobbled = w.decider.wobbled;
                let settled = w.decider.settle_look(seen, Some(white));
                if w.decider.wobbled && !wobbled {
                    info!(
                        "auto switch: arm {} looks unsteady ({}), waiting for it to settle",
                        seen.map_or("?", Arm::as_str),
                        w.evidence()
                    );
                }
                settled
            };
            if let Some(p) = w.decider.position {
                w.arm = Some(p);
            }
            (settled, settled.map(|_| w.evidence()).unwrap_or_default())
        };
        let change = match settled {
            Some(Settled::Change(arm)) => Some(arm),
            Some(Settled::First(arm)) => {
                self.first(d, arm, &evidence);
                None
            }
            None => None,
        };
        if let Some(arm) = change {
            let want = match arm {
                Arm::In => When::ArmIn,
                Arm::Parked => When::ArmParked,
            };
            let why = format!("arm {} ({evidence})", arm.as_str());
            if self.fire(&why, |r| r.when == want).is_none() {
                info!(
                    "{why}: no rule for it on `{}`, leaving it alone",
                    self.stage.scene().unwrap_or_default()
                );
            }
        }
        change
    }

    /// The first settled reading: if program is on one of the two camera scenes and the arm
    /// says the other, switch once. Any other scene on program is left alone. After a
    /// drop-out or freeze it's guarded: only a scene the switcher put on itself, unchanged
    /// since, is corrected — a camera picked by hand waits for the arm to move.
    fn first(&self, d: &AutoSwitchConfig, arm: Arm, evidence: &str) -> Option<String> {
        let (scope, overhead) = (d.scope_scene.as_ref()?, d.overhead_scene.as_ref()?);
        let _one = self.switching.lock().unwrap();
        let scene = self.stage.scene()?;
        let (after, guard, ours) = {
            let mut w = self.watch.lock().unwrap();
            w.see_program(Some(&scene));
            (w.after.clone(), w.guard.clone(), w.ours.clone())
        };
        let head = format!("auto switch: first reading {after}: arm {}", arm.as_str());
        let to = match arm {
            Arm::Parked if scene == scope.as_str() => overhead,
            Arm::In if scene == overhead.as_str() => scope,
            _ => {
                // After start it's worth a line; after every Wi-Fi blip it's noise.
                if guard.is_some() {
                    debug!("{head}, `{scene}` stays");
                } else {
                    info!("{head}, `{scene}` stays");
                }
                return None;
            }
        };
        if let Some(was) = guard {
            let unchanged = was.as_deref() == Some(scene.as_str());
            if !unchanged || ours.as_deref() != Some(scene.as_str()) {
                info!("{head}, `{scene}` was picked by hand: it stays until the arm moves");
                return None;
            }
        }
        let config = self.stage.config();
        let transition = transition_to(&config, to.as_str(), None);
        let why = format!("{head} ({evidence})");
        match self.stage.switch(to.as_str(), transition) {
            Ok(()) => {
                info!("{why}, {scene} → {to}");
                self.watch.lock().unwrap().ours = Some(to.to_string());
                self.visit.lock().unwrap().scene = None;
                Some(to.to_string())
            }
            Err(e) => {
                info!("{why}, {scene} → {to} FAILED: {e}");
                None
            }
        }
    }

    /// A window got focus. On a change of app, fires the first `focus` rule naming it;
    /// returns the scene it switched to.
    pub fn focus(&self, resource_class: &str, desktop_file: &str) -> Option<String> {
        let names = self
            .focus
            .lock()
            .unwrap()
            .feed(resource_class, desktop_file)?;
        let who = names.first().cloned().unwrap_or_default();
        self.fire(&format!("focus {who}"), |r| match &r.when {
            When::Focus { app } => names.contains(&app.trim().to_lowercase()),
            _ => false,
        })
    }

    /// The clock: `after` and `source-lost` rules on the scene on program, as of `now`. Each
    /// fires once per visit to the scene. Returns the scene it switched to.
    pub fn poll(&self, now: Instant) -> Option<String> {
        let scene = self.stage.scene()?;
        let config = self.stage.config();
        let rules = rules_for(&config, &scene);
        let due = {
            let mut v = self.visit.lock().unwrap();
            if v.scene.as_deref() != Some(scene.as_str()) {
                v.scene = Some(scene.clone());
                v.since = now;
                v.fired.clear();
            }
            let watched: Vec<&Id> = rules
                .iter()
                .filter_map(|r| match &r.when {
                    When::SourceLost { source, .. } => Some(source),
                    _ => None,
                })
                .collect();
            for source in watched {
                if self.stage.source_down(source.as_str()) == Some(true) {
                    v.down_since.entry(source.to_string()).or_insert(now);
                } else {
                    v.down_since.remove(source.as_str());
                }
            }
            let since = v.since;
            let due = rules.into_iter().find(|r| {
                !v.fired.contains(r)
                    && match &r.when {
                        When::After { seconds } => {
                            now.saturating_duration_since(since)
                                >= Duration::from_secs(u64::from(*seconds))
                        }
                        When::SourceLost { source, after_ms } => {
                            v.down_since.get(source.as_str()).is_some_and(|t| {
                                now.saturating_duration_since(*t)
                                    >= Duration::from_millis(u64::from(*after_ms))
                            })
                        }
                        _ => false,
                    }
            })?;
            v.fired.push(due.clone());
            due
        };
        let why = match &due.when {
            When::After { seconds } => format!("after {seconds} s"),
            When::SourceLost { source, .. } => format!("{source} lost"),
            w => w.kind().to_string(),
        };
        let _one = self.switching.lock().unwrap();
        if self.stage.scene().as_deref() != Some(scene.as_str()) {
            return None; // switched meanwhile: the rule was for the scene it left
        }
        self.go(&config, &scene, &due, &why)
    }

    /// Tries the rules of the scene on program, then the show-wide ones, and switches on the
    /// first that `pick` takes.
    fn fire(&self, why: &str, pick: impl Fn(&Rule) -> bool) -> Option<String> {
        let _one = self.switching.lock().unwrap();
        let scene = self.stage.scene().unwrap_or_default();
        let config = self.stage.config();
        let rule = rules_for(&config, &scene).into_iter().find(|r| pick(r))?;
        self.go(&config, &scene, &rule, why)
    }

    fn go(&self, config: &Config, scene: &str, rule: &Rule, why: &str) -> Option<String> {
        let to = match &rule.to {
            Target::Scene(id) => id.clone(),
            Target::Camera => self.camera()?,
        };
        if to.as_str() == scene {
            return None;
        }
        let transition = transition_to(config, to.as_str(), rule.transition);
        match self.stage.switch(to.as_str(), transition) {
            Ok(()) => {
                info!("{why}: {scene} -> {to}");
                self.watch.lock().unwrap().ours = Some(to.to_string());
                // A new visit starts at the clock's next look, even if program comes back
                // to `scene` before then.
                self.visit.lock().unwrap().scene = None;
                Some(to.to_string())
            }
            Err(e) => {
                info!("{why}: {scene} -> {to} FAILED: {e}");
                None
            }
        }
    }

    fn need_detector(&self) -> Result<&AutoSwitchConfig, String> {
        self.detector
            .as_ref()
            .ok_or_else(|| "there's no arm detector: add [auto_switch] with its source".into())
    }

    /// Reads the references again after they changed, and starts the decider over: its
    /// first settled reading with the new references is applied like one after start.
    fn reload(&self, d: &AutoSwitchConfig) -> Option<Limits> {
        let marks = self.refs.marks(d.mat);
        let lim = limits(&marks);
        let mut w = self.watch.lock().unwrap();
        w.marks = marks;
        w.limits = lim;
        w.decider = Decider::steady(d.hold, d.steady);
        w.after = "after the references changed".into();
        w.guard = None;
        w.looks.clear();
        lim
    }

    fn describe(&self) -> Value {
        let scene = self.stage.scene();
        let rules: Vec<Value> = scene
            .as_deref()
            .map(|s| rules_for(&self.stage.config(), s))
            .unwrap_or_default()
            .iter()
            .map(rule_json)
            .collect();
        let in_scene = {
            let v = self.visit.lock().unwrap();
            (v.scene == scene).then(|| v.since.elapsed().as_secs_f64())
        };
        let mut out = json!({
            "scene": scene,
            "rules": rules,
            "in_scene_s": in_scene,
        });
        let Some(d) = &self.detector else {
            out["detector"] = Value::Null;
            return out;
        };
        let w = self.watch.lock().unwrap();
        let refs = |m: &[(f64, f64)]| -> Vec<Value> {
            m.iter()
                .map(|(white, blue)| json!({ "white": white, "blue": blue }))
                .collect()
        };
        for (k, v) in [
            ("source", json!(d.source)),
            ("scope_scene", json!(d.scope_scene)),
            ("overhead_scene", json!(d.overhead_scene)),
            (
                "references",
                json!({ "in": refs(&w.marks.arm_in), "parked": refs(&w.marks.parked) }),
            ),
            (
                "limits",
                json!(w.limits.map(|l| json!({
                    "in_white": l.in_white,
                    "parked_white": l.parked_white,
                    "blue_floor": l.blue_floor,
                }))),
            ),
            ("calibrated", json!(w.limits.is_some())),
            ("arm", json!(w.arm.map(Arm::as_str))),
            ("frozen", json!(w.same >= STALE)),
        ] {
            out[k] = v;
        }
        out
    }
}

/// A rule as `/auto-switch` shows it: its `when` and settings, `to`, and its transition.
fn rule_json(r: &Rule) -> Value {
    let mut v = serde_json::to_value(&r.when).unwrap_or_else(|_| json!({}));
    v["to"] = match &r.to {
        Target::Scene(id) => json!(id),
        Target::Camera => json!("(camera)"),
    };
    if let Some(t) = r.transition {
        v["transition"] = json!(t);
    }
    v
}

impl castwright_api::auto_switch::AutoSwitch for Switcher {
    fn status(&self) -> Result<Value, String> {
        let mut out = self.describe();
        if let Some(d) = &self.detector {
            match self.stage.look() {
                Ok(rgb) => {
                    let (white, blue) = measure(&rgb, LOOK.0, LOOK.1, d.mat);
                    let lim = self.watch.lock().unwrap().limits;
                    out["white"] = json!(white);
                    out["blue"] = json!(blue);
                    out["sees"] = json!(classify(white, blue, lim.as_ref()).map(Arm::as_str));
                }
                Err(e) => out["look_error"] = json!(e),
            }
        }
        Ok(out)
    }

    fn calibrate(&self, position: &str) -> Result<Value, String> {
        let d = self.need_detector()?;
        let arm = Arm::parse(position).ok_or("position is in or parked")?;
        let rgb = self
            .stage
            .look()
            .map_err(|e| format!("no picture from `{}`: {e}", d.source))?;
        let path = self.refs.save(arm, &rgb)?;
        let lim = self.reload(d);
        info!(
            "auto switch: saved `{position}` reference {}{}",
            path.display(),
            if lim.is_some() {
                ""
            } else {
                "; not calibrated yet"
            }
        );
        let mut out = self.describe();
        out["saved"] = json!(path.display().to_string());
        Ok(out)
    }

    fn forget(&self, position: &str) -> Result<Value, String> {
        let d = self.need_detector()?;
        let arm = Arm::parse(position).ok_or("position is in or parked")?;
        let removed = self.refs.forget(arm);
        self.reload(d);
        info!("auto switch: removed {removed} `{position}` reference(s)");
        let mut out = self.describe();
        out["removed"] = json!(removed);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use castwright_api::auto_switch::AutoSwitch;

    const MAT: [f64; 4] = castwright_core::auto_switch::DEFAULT_MAT;
    const BLUE: [u8; 3] = [40, 90, 200];
    const WHITE: [u8; 3] = [230, 230, 230];
    const SKIN: [u8; 3] = [180, 120, 90];

    /// A look: the mat blue, with the share `white` of the mat's rows painted white from
    /// the top. `noise` shades a block outside the mat, so looks with different noise aren't identical.
    fn look(white: f64, noise: u8) -> Vec<u8> {
        let (w, h) = LOOK;
        let mut rgb = vec![0u8; (w * h * 3) as usize];
        let (y0, y1) = ((MAT[1] * h as f64) as u32, (MAT[3] * h as f64) as u32);
        let painted = y0 + ((y1 - y0) as f64 * white).round() as u32;
        for y in 0..h {
            for x in 0..w {
                let px = if y < painted && y >= y0 { WHITE } else { BLUE };
                let i = ((y * w + x) * 3) as usize;
                rgb[i..i + 3].copy_from_slice(&px);
            }
        }
        // A grey block outside the mat, its shade from `noise`.
        let shade = (u32::from(noise) * 6 % 256) as u8;
        for y in 75..h {
            for x in 130..w {
                let i = ((y * w + x) * 3) as usize;
                rgb[i..i + 3].copy_from_slice(&[shade; 3]);
            }
        }
        rgb
    }

    fn filled(px: [u8; 3]) -> Vec<u8> {
        px.repeat((LOOK.0 * LOOK.1) as usize)
    }

    #[test]
    fn hsv_follows_pils_formula() {
        // PIL: Image.new("RGB", (1, 1), c).convert("HSV").getpixel((0, 0))
        assert_eq!(hsv(40, 90, 200), (156, 204, 200));
        assert_eq!(hsv(230, 230, 230), (0, 0, 230));
        assert_eq!(hsv(255, 0, 0), (0, 255, 255));
        assert_eq!(
            hsv(0, 255, 0),
            (84, 255, 255),
            "84.999…, truncated as PIL does"
        );
        assert_eq!(hsv(255, 0, 128), (233, 255, 255));
    }

    #[test]
    fn measure_counts_white_and_blue_over_the_mat_only() {
        assert_eq!(measure(&filled(BLUE), LOOK.0, LOOK.1, MAT), (0.0, 1.0));
        assert_eq!(measure(&filled(WHITE), LOOK.0, LOOK.1, MAT), (1.0, 0.0));
        assert_eq!(measure(&filled(SKIN), LOOK.0, LOOK.1, MAT), (0.0, 0.0));
        let (white, blue) = measure(&look(0.5, 0), LOOK.0, LOOK.1, MAT);
        assert!((white - 0.5).abs() < 0.03, "{white}");
        assert!((white + blue - 1.0).abs() < 1e-9);
        // White outside the mat doesn't count.
        let mut rgb = filled(BLUE);
        let i = ((80 * LOOK.0 + 150) * 3) as usize;
        rgb[i..i + 3].copy_from_slice(&WHITE);
        assert_eq!(measure(&rgb, LOOK.0, LOOK.1, MAT), (0.0, 1.0));
    }

    fn marks(arm_in: &[(f64, f64)], parked: &[(f64, f64)]) -> Marks {
        Marks {
            arm_in: arm_in.to_vec(),
            parked: parked.to_vec(),
        }
    }

    #[test]
    fn limits_need_both_positions_told_apart() {
        assert_eq!(limits(&marks(&[], &[(0.0, 0.9)])), None);
        assert_eq!(limits(&marks(&[(0.3, 0.6)], &[])), None);
        assert_eq!(limits(&marks(&[(0.04, 0.8)], &[(0.0, 0.9)])), None);
        let l = limits(&marks(
            &[(0.30, 0.6), (0.40, 0.5)],
            &[(0.05, 0.9), (0.10, 0.8)],
        ))
        .unwrap();
        assert!((l.in_white - 0.22).abs() < 1e-9, "{l:?}");
        assert!((l.parked_white - 0.18).abs() < 1e-9, "{l:?}");
        assert!((l.blue_floor - 0.4).abs() < 1e-9, "{l:?}");
    }

    #[test]
    fn classify_needs_white_for_in_and_blue_for_parked() {
        let l = limits(&marks(&[(0.30, 0.6)], &[(0.10, 0.8)])).unwrap();
        assert_eq!(classify(0.30, 0.0, Some(&l)), Some(Arm::In));
        assert_eq!(classify(0.05, 0.9, Some(&l)), Some(Arm::Parked));
        // Someone leaning over the bench: no white, no blue.
        assert_eq!(classify(0.05, 0.1, Some(&l)), None);
        // In between.
        assert_eq!(classify(0.20, 0.7, Some(&l)), None);
        assert_eq!(classify(0.9, 0.0, None), None);
    }

    #[test]
    fn the_decider_holds_and_acts_only_on_a_change() {
        let mut d = Decider::new(3);
        use Arm::*;
        // The first sure position is the baseline, not a change.
        assert_eq!(d.feed(Some(Parked)), None);
        assert_eq!(d.feed(Some(Parked)), None);
        assert_eq!(d.feed(Some(Parked)), None);
        assert_eq!(d.position, Some(Parked));
        // Two looks then an unsure one: the count starts over.
        assert_eq!(d.feed(Some(In)), None);
        assert_eq!(d.feed(Some(In)), None);
        assert_eq!(d.feed(None), None);
        assert_eq!(d.feed(Some(In)), None);
        assert_eq!(d.feed(Some(In)), None);
        assert_eq!(d.feed(Some(In)), Some(In));
        // Staying put is no change.
        for _ in 0..5 {
            assert_eq!(d.feed(Some(In)), None);
        }
        assert_eq!(d.feed(Some(Parked)), None);
        assert_eq!(d.feed(Some(In)), None, "back to where it was");
        assert_eq!(d.feed(Some(Parked)), None);
        assert_eq!(d.feed(Some(Parked)), None);
        assert_eq!(d.feed(Some(Parked)), Some(Parked));
    }

    #[test]
    fn focus_reports_each_change_of_app_once() {
        let mut f = Focus::new();
        let names = |v: &[&str]| Some(v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(
            f.feed("org.sigrok.PulseView", ""),
            names(&["org.sigrok.pulseview"])
        );
        assert_eq!(f.feed("org.sigrok.pulseview", ""), None, "same app again");
        assert_eq!(
            f.feed("OpenBoardView-bin", "openboardview"),
            names(&["openboardview-bin", "openboardview"])
        );
        assert_eq!(f.feed("", ""), None);
        assert_eq!(f.feed("", "burnwright"), names(&["burnwright"]));
    }

    /// The bench's scenes and its older `[auto_switch]` table.
    const BENCH: &str = r##"
schema_version = 1
[[source]]
id = "mevo"
name = "Mevo"
kind = "color"
color = "#000000"
[[source]]
id = "pixy"
name = "Pixy"
kind = "color"
color = "#000000"
[[scene]]
id = "scope"
name = "Scope"
[[scene]]
id = "overhead"
name = "Overhead"
[[scene]]
id = "logic"
name = "Logic"
[[scene]]
id = "board"
name = "Board"
[[scene]]
id = "chip"
name = "Chip"
[[scene]]
id = "intro"
name = "Intro"

[auto_switch]
source = "mevo"
scope_scene = "scope"
overhead_scene = "overhead"
interval_ms = 1000
[auto_switch.apps]
"org.sigrok.PulseView" = "logic"
openboardview = "board"
burnwright = "chip"
"##;

    /// A stage with a scene on program, the look it's showing, the config, which sources
    /// are down, and the switches it made.
    struct Fake {
        scene: Mutex<String>,
        look: Mutex<Option<Vec<u8>>>,
        config: Mutex<Config>,
        down: Mutex<Vec<String>>,
        switches: Mutex<Vec<String>>,
        transitions: Mutex<Vec<TransitionSpec>>,
    }

    impl Fake {
        fn new(config: Config, scene: &str) -> Arc<Self> {
            Arc::new(Self {
                scene: Mutex::new(scene.into()),
                look: Mutex::new(Some(look(0.0, 0))),
                config: Mutex::new(config),
                down: Mutex::default(),
                switches: Mutex::default(),
                transitions: Mutex::default(),
            })
        }
        fn switches(&self) -> Vec<String> {
            self.switches.lock().unwrap().clone()
        }
    }

    impl Stage for Fake {
        fn look(&self) -> Result<Vec<u8>, String> {
            self.look
                .lock()
                .unwrap()
                .clone()
                .ok_or("no frame yet".into())
        }
        fn scene(&self) -> Option<String> {
            Some(self.scene.lock().unwrap().clone())
        }
        fn switch(&self, scene: &str, t: TransitionSpec) -> Result<(), String> {
            *self.scene.lock().unwrap() = scene.into();
            self.switches.lock().unwrap().push(scene.into());
            self.transitions.lock().unwrap().push(t);
            Ok(())
        }
        fn config(&self) -> Config {
            self.config.lock().unwrap().clone()
        }
        fn source_down(&self, source: &str) -> Option<bool> {
            Some(self.down.lock().unwrap().iter().any(|s| s == source))
        }
    }

    fn bench() -> Config {
        Config::from_toml(BENCH).unwrap()
    }

    fn cfg() -> AutoSwitchConfig {
        bench().auto_switch.unwrap()
    }

    fn rig(dir: &Path) -> (Arc<Fake>, Switcher) {
        let fake = Fake::new(bench(), "overhead");
        let s = Switcher::new(Some(cfg()), Refs::new(dir.to_path_buf()), fake.clone());
        (fake, s)
    }

    fn tempdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cw-auto-switch-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    /// Shows `white` for `n` looks.
    fn show(fake: &Fake, s: &Switcher, white: f64, n: u32) -> Vec<Option<Arm>> {
        (0..n)
            .map(|i| {
                *fake.look.lock().unwrap() = Some(look(white, i as u8));
                s.tick()
            })
            .collect()
    }

    /// Looks at these whites, each a new frame.
    fn show_each(fake: &Fake, s: &Switcher, whites: &[f64]) -> Vec<Option<Arm>> {
        whites
            .iter()
            .enumerate()
            .map(|(i, w)| {
                *fake.look.lock().unwrap() = Some(look(*w, 100 + i as u8));
                s.tick()
            })
            .collect()
    }

    /// Calibrated (parked at 0.0, in at 0.5), parked and settled on overhead.
    fn settled_rig(name: &str, hold: u32) -> (Arc<Fake>, Switcher) {
        let dir = tempdir(name);
        let fake = Fake::new(bench(), "overhead");
        let s = Switcher::new(
            Some(AutoSwitchConfig { hold, ..cfg() }),
            Refs::new(dir),
            fake.clone(),
        );
        *fake.look.lock().unwrap() = Some(look(0.0, 0));
        s.calibrate("parked").unwrap();
        *fake.look.lock().unwrap() = Some(look(0.5, 0));
        s.calibrate("in").unwrap();
        show(&fake, &s, 0.0, hold + 1);
        (fake, s)
    }

    #[test]
    fn the_decider_waits_out_looks_that_wobble() {
        use Arm::*;
        let mut d = Decider::steady(3, 0.1);
        for _ in 0..3 {
            d.settle_look(Some(Parked), Some(0.05));
        }
        // A glitch: "in" three times, but all over the place.
        assert_eq!(d.settle_look(Some(In), Some(0.56)), None);
        assert_eq!(d.settle_look(Some(In), Some(0.82)), None);
        assert_eq!(d.settle_look(Some(In), Some(0.37)), None);
        assert!(d.wobbled);
        // Back to parked: the candidate's gone, nothing changed.
        assert_eq!(d.settle_look(Some(Parked), Some(0.05)), None);
        assert_eq!(d.position, Some(Parked));
        // A real swing: one look on the way in, then it settles.
        assert_eq!(d.settle_look(Some(In), Some(0.19)), None);
        assert_eq!(d.settle_look(Some(In), Some(0.257)), None);
        assert_eq!(
            d.settle_look(Some(In), Some(0.26)),
            Some(Settled::Change(In))
        );
        assert!(!d.wobbled);
    }

    #[test]
    fn real_arm_moves_from_the_bench_logs_pass_and_the_jumpy_one_doesnt() {
        // `looks white/blue` logged with real switches on the bench, 12-19 (hold 6).
        let real: [&[f64]; 4] = [
            &[0.189, 0.257, 0.260, 0.255, 0.256, 0.262],
            &[0.262, 0.242, 0.250, 0.272, 0.263, 0.273],
            &[0.191, 0.242, 0.240, 0.270, 0.247, 0.228],
            &[0.146, 0.048, 0.046, 0.050, 0.049, 0.052],
        ];
        for whites in real {
            let w = whites.iter().copied().collect();
            assert!(Decider::is_steady(&w, 0.1), "{whites:?}");
        }
        // "arm in" on `chip-programmer` at 09:33:57 with nobody moving the arm.
        let jumpy: std::collections::VecDeque<f64> =
            [0.558, 0.816, 0.599, 0.594, 0.369, 0.205].into();
        assert!(!Decider::is_steady(&jumpy, 0.1));
    }

    #[test]
    fn a_picture_glitch_doesnt_switch_but_a_real_swing_does() {
        let (fake, s) = settled_rig("glitch", 3);
        assert!(fake.switches().is_empty());
        // A 1–2 s smear or flicker: "in" by white, but jumping between looks, then gone.
        let glitch = show_each(&fake, &s, &[0.35, 0.9, 0.45, 0.95, 0.0, 0.0, 0.0]);
        assert!(glitch.iter().all(Option::is_none), "{glitch:?}");
        assert!(fake.switches().is_empty(), "{:?}", fake.switches());
        // The arm swings in and stays: a look on the way, then three steady ones.
        let swing = show_each(&fake, &s, &[0.3, 0.5, 0.5, 0.52]);
        assert_eq!(swing, [None, None, None, Some(Arm::In)]);
        assert_eq!(fake.switches(), ["scope"]);
    }

    #[test]
    fn a_held_frame_is_not_more_evidence() {
        let (fake, s) = settled_rig("held", 3);
        // One "in" frame that the camera keeps repeating (a smear held to the next keyframe).
        *fake.look.lock().unwrap() = Some(look(0.5, 7));
        for _ in 0..5 {
            assert_eq!(s.tick(), None);
        }
        assert!(fake.switches().is_empty());
        // New frames that agree do switch.
        assert_eq!(show_each(&fake, &s, &[0.5, 0.51]), [None, Some(Arm::In)]);
        assert_eq!(fake.switches(), ["scope"]);
    }

    #[test]
    fn calibrated_arm_switches_cameras_and_leaves_other_scenes_alone() {
        let dir = tempdir("arm");
        let (fake, s) = rig(&dir);
        // Not calibrated: nothing happens.
        show(&fake, &s, 0.6, 5);
        assert!(!s.calibrated());
        assert!(fake.switches().is_empty());
        // Calibrate parked, then in.
        *fake.look.lock().unwrap() = Some(look(0.0, 0));
        s.calibrate("parked").unwrap();
        *fake.look.lock().unwrap() = Some(look(0.5, 0));
        let st = s.calibrate("in").unwrap();
        assert_eq!(st["calibrated"], true, "{st}");
        assert_eq!(st["references"]["in"].as_array().unwrap().len(), 1);
        // The arm parked with overhead on program: the first reading agrees, nothing to do.
        assert_eq!(show(&fake, &s, 0.0, 3), [None, None, None]);
        assert!(fake.switches().is_empty());
        // Swung in: after three looks, overhead → scope.
        assert_eq!(show(&fake, &s, 0.5, 3), [None, None, Some(Arm::In)]);
        assert_eq!(fake.switches(), ["scope"]);
        assert_eq!(s.camera(), Some(Id::new("scope")));
        // A scene picked by hand isn't fought.
        *fake.scene.lock().unwrap() = "logic".into();
        assert_eq!(show(&fake, &s, 0.0, 3), [None, None, Some(Arm::Parked)]);
        assert_eq!(fake.switches(), ["scope"]);
        assert_eq!(&*fake.scene.lock().unwrap(), "logic");
        // Forgetting a position stops the arm.
        let st = s.forget("in").unwrap();
        assert_eq!(st["removed"], 1);
        assert!(!s.calibrated());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_decider_reports_the_first_reading_after_a_restart() {
        let mut d = Decider::new(2);
        use Arm::*;
        assert_eq!(d.settle(Some(Parked)), None);
        assert_eq!(d.settle(Some(Parked)), Some(Settled::First(Parked)));
        assert_eq!(d.settle(Some(Parked)), None, "staying put");
        // Restarted: the same position again is a first reading…
        d.restart();
        assert_eq!(d.settle(Some(Parked)), None);
        assert_eq!(d.settle(Some(Parked)), Some(Settled::First(Parked)));
        // …and a different one is a change.
        d.restart();
        assert_eq!(d.settle(Some(In)), None);
        assert_eq!(d.settle(Some(In)), Some(Settled::Change(In)));
    }

    /// A calibrated rig with `scene` on program and `hold` 3.
    fn calibrated(name: &str, scene: &str) -> (PathBuf, Arc<Fake>, Switcher) {
        let dir = tempdir(name);
        let fake = Fake::new(bench(), scene);
        let s = Switcher::new(Some(cfg()), Refs::new(dir.clone()), fake.clone());
        *fake.look.lock().unwrap() = Some(look(0.0, 0));
        s.calibrate("parked").unwrap();
        *fake.look.lock().unwrap() = Some(look(0.5, 0));
        s.calibrate("in").unwrap();
        (dir, fake, s)
    }

    #[test]
    fn first_reading_on_scope_with_the_arm_parked_goes_overhead_once() {
        let (dir, fake, s) = calibrated("first-scope", "scope");
        assert_eq!(show(&fake, &s, 0.0, 2), [None, None]);
        assert!(fake.switches().is_empty(), "not settled yet");
        show(&fake, &s, 0.0, 1);
        assert_eq!(fake.switches(), ["overhead"]);
        // Still parked: once only, even if scope is picked by hand again.
        *fake.scene.lock().unwrap() = "scope".into();
        show(&fake, &s, 0.0, 10);
        assert_eq!(fake.switches(), ["overhead"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn first_reading_on_overhead_with_the_arm_in_goes_to_scope() {
        let (dir, fake, s) = calibrated("first-in", "overhead");
        show(&fake, &s, 0.5, 3);
        assert_eq!(fake.switches(), ["scope"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn first_reading_on_overhead_with_the_arm_parked_does_nothing() {
        let (dir, fake, s) = calibrated("first-overhead", "overhead");
        show(&fake, &s, 0.0, 10);
        assert!(fake.switches().is_empty());
        assert_eq!(s.camera(), Some(Id::new("overhead")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn first_reading_leaves_a_non_camera_scene_alone() {
        for white in [0.0, 0.5] {
            let (dir, fake, s) = calibrated("first-other", "logic");
            show(&fake, &s, white, 10);
            assert!(fake.switches().is_empty(), "arm at {white}");
            assert_eq!(&*fake.scene.lock().unwrap(), "logic");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn first_reading_after_a_frozen_picture_leaves_a_hand_pick_alone() {
        let (dir, fake, s) = calibrated("first-frozen", "overhead");
        show(&fake, &s, 0.0, 3);
        assert!(fake.switches().is_empty());
        // The picture freezes; meanwhile scope is picked by hand.
        *fake.look.lock().unwrap() = Some(look(0.0, 0));
        for _ in 0..(STALE + 5) {
            assert_eq!(s.tick(), None);
        }
        assert_eq!(s.status().unwrap()["frozen"], true);
        *fake.scene.lock().unwrap() = "scope".into();
        // It moves again, still parked: the first reading disagrees with program, but scope
        // was picked by hand, so it stays until the arm moves.
        show(&fake, &s, 0.0, 10);
        assert!(fake.switches().is_empty());
        // The arm swings in and parks again: that's a move, and it goes overhead.
        show(&fake, &s, 0.5, 3);
        show(&fake, &s, 0.0, 3);
        assert_eq!(fake.switches(), ["overhead"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn first_reading_after_a_drop_out_leaves_a_hand_pick_alone() {
        let (dir, fake, s) = calibrated("first-drop", "overhead");
        show(&fake, &s, 0.0, 3);
        // The source goes down; scope is picked by hand meanwhile.
        fake.down.lock().unwrap().push("mevo".into());
        assert_eq!(show(&fake, &s, 0.0, 5), [None; 5]);
        assert!(fake.switches().is_empty(), "nothing while it's down");
        *fake.scene.lock().unwrap() = "scope".into();
        fake.down.lock().unwrap().clear();
        show(&fake, &s, 0.0, 10);
        assert!(fake.switches().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_drop_out_doesnt_undo_overhead_picked_by_hand_with_the_arm_in() {
        let (dir, fake, s) = calibrated("hand-overhead", "overhead");
        // Arm in: the first reading puts scope on.
        show(&fake, &s, 0.5, 3);
        assert_eq!(fake.switches(), ["scope"]);
        // Overhead picked by hand, arm still in.
        *fake.scene.lock().unwrap() = "overhead".into();
        show(&fake, &s, 0.5, 5);
        // A Wi-Fi blip.
        fake.down.lock().unwrap().push("mevo".into());
        show(&fake, &s, 0.5, 3);
        fake.down.lock().unwrap().clear();
        show(&fake, &s, 0.5, 10);
        assert_eq!(fake.switches(), ["scope"], "overhead stays");
        assert_eq!(&*fake.scene.lock().unwrap(), "overhead");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_hand_pick_during_a_drop_out_isnt_undone_even_if_it_comes_back() {
        let (dir, fake, s) = calibrated("hand-back", "overhead");
        show(&fake, &s, 0.5, 3);
        assert_eq!(fake.switches(), ["scope"]);
        // During a drop-out, overhead is picked by hand and then scope again.
        fake.down.lock().unwrap().push("mevo".into());
        show(&fake, &s, 0.5, 1);
        *fake.scene.lock().unwrap() = "overhead".into();
        show(&fake, &s, 0.5, 1);
        *fake.scene.lock().unwrap() = "scope".into();
        show(&fake, &s, 0.5, 1);
        // …and overhead again, right before it's back.
        *fake.scene.lock().unwrap() = "overhead".into();
        fake.down.lock().unwrap().clear();
        show(&fake, &s, 0.5, 10);
        assert_eq!(fake.switches(), ["scope"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_arm_parking_during_a_drop_out_goes_overhead_after_it() {
        let (dir, fake, s) = calibrated("drop-parks", "overhead");
        show(&fake, &s, 0.5, 3);
        assert_eq!(fake.switches(), ["scope"], "set by the auto switch");
        fake.down.lock().unwrap().push("mevo".into());
        show(&fake, &s, 0.5, 3);
        // Parked while the camera was gone.
        fake.down.lock().unwrap().clear();
        show(&fake, &s, 0.0, 3);
        assert_eq!(fake.switches(), ["scope", "overhead"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn first_reading_after_a_drop_out_corrects_a_scene_the_switcher_put_on() {
        let mut c = bench();
        add(
            &mut c,
            "intro",
            "when = \"after\"\nseconds = 5\nto = \"overhead\"",
        );
        let dir = tempdir("ours");
        let fake = Fake::new(c, "intro");
        let s = Switcher::new(Some(cfg()), Refs::new(dir.clone()), fake.clone());
        *fake.look.lock().unwrap() = Some(look(0.0, 0));
        s.calibrate("parked").unwrap();
        *fake.look.lock().unwrap() = Some(look(0.5, 0));
        s.calibrate("in").unwrap();
        // The arm is in while intro runs: not a camera scene, it stays.
        show(&fake, &s, 0.5, 3);
        assert!(fake.switches().is_empty());
        // Intro's own rule puts overhead on, though the arm is in.
        let t0 = Instant::now();
        s.poll(t0);
        assert_eq!(s.poll(t0 + Duration::from_secs(5)), Some("overhead".into()));
        show(&fake, &s, 0.5, 2);
        // A blip: the first reading after it may correct the switcher's own scene.
        fake.down.lock().unwrap().push("mevo".into());
        show(&fake, &s, 0.5, 2);
        fake.down.lock().unwrap().clear();
        show(&fake, &s, 0.5, 3);
        assert_eq!(fake.switches(), ["overhead", "scope"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_hand_pick_before_the_first_reading_at_start_is_still_corrected() {
        // Start-up is unchanged: no history, so the first reading applies.
        let (dir, fake, s) = calibrated("start-hand", "overhead");
        *fake.scene.lock().unwrap() = "scope".into();
        show(&fake, &s, 0.0, 3);
        assert_eq!(fake.switches(), ["overhead"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_frozen_picture_holds_off() {
        let dir = tempdir("stale");
        let fake = Fake::new(bench(), "overhead");
        // A hold longer than STALE, so a frozen picture can't confirm a change on its own.
        let s = Switcher::new(
            Some(AutoSwitchConfig {
                hold: STALE + 10,
                ..cfg()
            }),
            Refs::new(dir.clone()),
            fake.clone(),
        );
        s.calibrate("parked").unwrap();
        *fake.look.lock().unwrap() = Some(look(0.5, 0));
        s.calibrate("in").unwrap();
        show(&fake, &s, 0.0, STALE + 10);
        // The same arm-in picture, over and over: frozen, so nothing happens.
        *fake.look.lock().unwrap() = Some(look(0.5, 0));
        for _ in 0..(3 * STALE) {
            assert_eq!(s.tick(), None);
        }
        assert!(fake.switches().is_empty());
        assert_eq!(s.status().unwrap()["frozen"], true);
        // The picture moves again: the arm counts.
        let moved = show(&fake, &s, 0.5, STALE + 15);
        assert!(moved.contains(&Some(Arm::In)), "{moved:?}");
        assert_eq!(fake.switches(), ["scope"]);
        assert_eq!(s.status().unwrap()["frozen"], false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn focus_follows_apps_and_the_hud_follows_the_arm() {
        let dir = tempdir("focus");
        let (fake, s) = rig(&dir);
        assert_eq!(s.focus("org.sigrok.pulseview", ""), Some("logic".into()));
        assert_eq!(s.focus("org.sigrok.pulseview", ""), None);
        // The HUD before the arm is sure: overhead.
        assert_eq!(s.focus("benchhud", ""), Some("overhead".into()));
        // Other apps do nothing.
        assert_eq!(s.focus("firefox", ""), None);
        assert_eq!(&*fake.scene.lock().unwrap(), "overhead");
        // The arm in: the HUD means scope.
        *fake.look.lock().unwrap() = Some(look(0.0, 0));
        s.calibrate("parked").unwrap();
        *fake.look.lock().unwrap() = Some(look(0.5, 0));
        s.calibrate("in").unwrap();
        show(&fake, &s, 0.5, 3);
        assert_eq!(s.camera(), Some(Id::new("scope")));
        s.focus("burnwright", "");
        assert_eq!(s.focus("benchhud", ""), Some("scope".into()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A config with no `[auto_switch]`: rules only.
    fn rules_only(extra: &str) -> Config {
        let base = BENCH.split("[auto_switch]").next().unwrap();
        Config::from_toml(&format!("{base}\n{extra}")).unwrap()
    }

    fn add(c: &mut Config, scene: &str, rule: &str) {
        let r: castwright_core::switch_rules::SwitchRule = toml::from_str(rule).unwrap();
        c.scenes
            .iter_mut()
            .find(|s| s.id.as_str() == scene)
            .unwrap()
            .switch
            .push(r);
        assert!(c.validate().is_empty(), "{:?}", c.validate());
    }

    #[test]
    fn after_fires_once_per_visit_with_its_transition() {
        let mut c = rules_only("[transition]\ntype = \"fade\"\nms = 250\n");
        add(
            &mut c,
            "intro",
            "when = \"after\"\nseconds = 90\nto = \"overhead\"\ntransition = { type = \"fade\", ms = 800 }",
        );
        add(
            &mut c,
            "logic",
            "when = \"after\"\nseconds = 5\nto = \"intro\"",
        );
        let fake = Fake::new(c, "intro");
        let s = Switcher::new(None, Refs::new(tempdir("after")), fake.clone());
        let t0 = Instant::now();
        assert_eq!(s.poll(t0), None);
        assert_eq!(s.poll(t0 + Duration::from_secs(89)), None);
        assert_eq!(
            s.poll(t0 + Duration::from_secs(90)),
            Some("overhead".into())
        );
        assert_eq!(
            *fake.transitions.lock().unwrap(),
            [TransitionSpec::Fade { ms: 800 }],
            "the rule's own transition"
        );
        // Overhead has no rules: it stays put however long.
        assert_eq!(s.poll(t0 + Duration::from_secs(10_000)), None);
        // Picked by hand: a new visit, so the clock starts again.
        *fake.scene.lock().unwrap() = "logic".into();
        let t1 = t0 + Duration::from_secs(20_000);
        assert_eq!(s.poll(t1), None);
        assert_eq!(s.poll(t1 + Duration::from_secs(5)), Some("intro".into()));
        assert_eq!(
            fake.transitions.lock().unwrap()[1],
            TransitionSpec::Fade { ms: 250 },
            "no rule or scene transition: the show's"
        );
        // Back in intro: its rule fires again on this new visit.
        let t2 = t1 + Duration::from_secs(5);
        assert_eq!(s.poll(t2), None);
        assert_eq!(
            s.poll(t2 + Duration::from_secs(90)),
            Some("overhead".into())
        );
        assert_eq!(fake.switches(), ["overhead", "intro", "overhead"]);
    }

    #[test]
    fn source_lost_falls_back_after_its_grace_and_counts_from_the_loss() {
        let mut c = rules_only("");
        add(
            &mut c,
            "overhead",
            "when = \"source-lost\"\nsource = \"mevo\"\nafter_ms = 3000\nto = \"chip\"",
        );
        c.scenes
            .iter_mut()
            .find(|s| s.id.as_str() == "chip")
            .unwrap()
            .transition = Some(TransitionSpec::Fade { ms: 400 });
        let fake = Fake::new(c, "overhead");
        let s = Switcher::new(None, Refs::new(tempdir("lost")), fake.clone());
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        assert_eq!(s.poll(at(0)), None);
        // Down for a moment and back: nothing.
        fake.down.lock().unwrap().push("mevo".into());
        assert_eq!(s.poll(at(1000)), None);
        fake.down.lock().unwrap().clear();
        assert_eq!(s.poll(at(2000)), None);
        // Down and staying down: after 3 s of it, fall back.
        fake.down.lock().unwrap().push("mevo".into());
        assert_eq!(s.poll(at(5000)), None);
        assert_eq!(s.poll(at(7000)), None);
        assert_eq!(s.poll(at(8000)), Some("chip".into()));
        assert_eq!(
            *fake.transitions.lock().unwrap(),
            [TransitionSpec::Fade { ms: 400 }],
            "the target scene's transition"
        );
        // Picked back by hand while it's still down: it's been down well over 3 s, so it
        // falls back again on the next look of this new visit.
        *fake.scene.lock().unwrap() = "overhead".into();
        assert_eq!(s.poll(at(9000)), Some("chip".into()));
        // Once it's back, overhead holds.
        fake.down.lock().unwrap().clear();
        *fake.scene.lock().unwrap() = "overhead".into();
        assert_eq!(s.poll(at(20_000)), None);
        assert_eq!(s.poll(at(40_000)), None);
    }

    #[test]
    fn scene_rules_come_before_show_wide_ones_and_old_keys() {
        let mut c = bench();
        // Show-wide: PulseView goes to the board scene…
        c.switch.push(
            toml::from_str("when = \"focus\"\napp = \"org.sigrok.pulseview\"\nto = \"board\"")
                .unwrap(),
        );
        // …but from chip it goes to intro.
        add(
            &mut c,
            "chip",
            "when = \"focus\"\napp = \"ORG.SIGROK.PULSEVIEW\"\nto = \"intro\"",
        );
        let fake = Fake::new(c, "overhead");
        let s = Switcher::new(Some(cfg()), Refs::new(tempdir("order")), fake.clone());
        assert_eq!(
            s.focus("org.sigrok.pulseview", ""),
            Some("board".into()),
            "show-wide before [auto_switch].apps"
        );
        assert_eq!(
            s.focus("burnwright", ""),
            Some("chip".into()),
            "the old apps table still works"
        );
        assert_eq!(
            s.focus("org.sigrok.pulseview", ""),
            Some("intro".into()),
            "the scene's own rule first"
        );
    }

    #[test]
    fn without_a_detector_the_arm_is_off_and_calibrating_says_why() {
        let mut c = rules_only("");
        add(
            &mut c,
            "intro",
            "when = \"after\"\nseconds = 1\nto = \"overhead\"",
        );
        let fake = Fake::new(c, "intro");
        let s = Switcher::new(None, Refs::new(tempdir("nodetector")), fake.clone());
        assert_eq!(s.tick(), None);
        assert!(s.calibrate("in").unwrap_err().contains("no arm detector"));
        let st = s.status().unwrap();
        assert_eq!(st["detector"], Value::Null);
        assert_eq!(st["rules"][0]["when"], "after");
        assert_eq!(st["rules"][0]["to"], "overhead");
    }

    #[test]
    fn references_of_another_size_are_scaled() {
        let dir = tempdir("refs");
        let refs = Refs::new(dir.clone());
        refs.save(Arm::Parked, &look(0.0, 0)).unwrap();
        // An obs-sceneswitch reference: 640×360, half white over the mat.
        let big = image::imageops::resize(
            &image::RgbImage::from_raw(LOOK.0, LOOK.1, look(0.5, 0)).unwrap(),
            640,
            360,
            image::imageops::FilterType::Nearest,
        );
        let folder = dir.join("refs/in");
        std::fs::create_dir_all(&folder).unwrap();
        big.save(folder.join("20261201-120000.png")).unwrap();
        let m = refs.marks(MAT);
        assert_eq!(m.parked, [(0.0, 1.0)]);
        assert_eq!(m.arm_in.len(), 1);
        assert!((m.arm_in[0].0 - 0.5).abs() < 0.05, "{m:?}");
        assert_eq!(refs.forget(Arm::In), 1);
        assert!(refs.marks(MAT).arm_in.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
