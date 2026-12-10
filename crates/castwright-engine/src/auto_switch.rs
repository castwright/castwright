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

use castwright_core::auto_switch::AutoSwitchConfig;
use castwright_core::model::Id;
use serde_json::{Value, json};
use tracing::info;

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

/// Turns a stream of looks into at most one decision per real change of position.
#[derive(Debug, Clone)]
pub struct Decider {
    hold: u32,
    /// The last position it was sure of.
    pub position: Option<Arm>,
    candidate: Option<Arm>,
    count: u32,
}

impl Decider {
    pub fn new(hold: u32) -> Self {
        Self {
            hold: hold.max(1),
            position: None,
            candidate: None,
            count: 0,
        }
    }

    /// The new position on a confirmed change, else `None`. The first sure position sets
    /// the baseline; it isn't a change.
    pub fn feed(&mut self, seen: Option<Arm>) -> Option<Arm> {
        let Some(seen) = seen.filter(|s| Some(*s) != self.position) else {
            self.candidate = None;
            self.count = 0;
            return None;
        };
        if Some(seen) == self.candidate {
            self.count += 1;
        } else {
            self.candidate = Some(seen);
            self.count = 1;
        }
        if self.count >= self.hold {
            let first = self.position.is_none();
            self.position = Some(seen);
            self.candidate = None;
            self.count = 0;
            return (!first).then_some(seen);
        }
        None
    }
}

/// What a change of focus asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Scene(Id),
    /// The HUD: whichever camera scene the arm says.
    Camera,
}

/// Turns window activations into at most one [`Target`] per change of app.
#[derive(Debug, Clone)]
pub struct Focus {
    /// Window class (lower case) → scene.
    apps: BTreeMap<String, Id>,
    hud: String,
    /// The app that had focus last time.
    last: Option<String>,
}

impl Focus {
    pub fn new(apps: BTreeMap<String, Id>, hud: &str) -> Self {
        Self {
            apps: apps
                .into_iter()
                .map(|(k, v)| (k.trim().to_lowercase(), v))
                .collect(),
            hud: hud.trim().to_lowercase(),
            last: None,
        }
    }

    /// KWin's `resourceClass` and `desktopFileName` for the window that got focus.
    pub fn feed(&mut self, resource_class: &str, desktop_file: &str) -> Option<Target> {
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
        if let Some(scene) = names.iter().find_map(|n| self.apps.get(n)) {
            return Some(Target::Scene(scene.clone()));
        }
        names.contains(&self.hud).then_some(Target::Camera)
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
    /// Cuts program to `scene`.
    fn switch(&self, scene: &str) -> Result<(), String>;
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
}

/// The arm watcher and the focus follower, sharing the arm's position and a lock so one
/// doesn't switch between the other reading the scene and setting it.
pub struct Switcher {
    cfg: AutoSwitchConfig,
    refs: Refs,
    stage: Arc<dyn Stage>,
    watch: Mutex<Watch>,
    focus: Mutex<Focus>,
    switching: Mutex<()>,
}

impl Switcher {
    pub fn new(cfg: AutoSwitchConfig, refs: Refs, stage: Arc<dyn Stage>) -> Self {
        let marks = refs.marks(cfg.mat);
        let limits = limits(&marks);
        Self {
            focus: Mutex::new(Focus::new(cfg.apps.clone(), &cfg.hud)),
            watch: Mutex::new(Watch {
                decider: Decider::new(cfg.hold),
                arm: None,
                marks,
                limits,
                last: None,
                same: 0,
            }),
            switching: Mutex::new(()),
            cfg,
            refs,
            stage,
        }
    }

    pub fn config(&self) -> &AutoSwitchConfig {
        &self.cfg
    }

    /// Whether both positions are calibrated and can be told apart.
    pub fn calibrated(&self) -> bool {
        self.watch.lock().unwrap().limits.is_some()
    }

    /// The camera scene for the arm's last sure position: overhead until it's sure.
    pub fn camera(&self) -> Id {
        match self.watch.lock().unwrap().arm {
            Some(Arm::In) => self.cfg.scope_scene.clone(),
            _ => self.cfg.overhead_scene.clone(),
        }
    }

    /// One look: measure, decide, and switch on a confirmed change. Returns the change.
    pub fn tick(&self) -> Option<Arm> {
        let rgb = self.stage.look().ok()?;
        let change = {
            let mut w = self.watch.lock().unwrap();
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
                    self.cfg.source
                );
            }
            let seen = if w.same >= STALE {
                None
            } else {
                let (white, blue) = measure(&rgb, LOOK.0, LOOK.1, self.cfg.mat);
                classify(white, blue, w.limits.as_ref())
            };
            let change = w.decider.feed(seen);
            if let Some(p) = w.decider.position {
                w.arm = Some(p);
            }
            change
        };
        if let Some(arm) = change {
            self.arm_moved(arm);
        }
        change
    }

    fn arm_moved(&self, arm: Arm) {
        let _one = self.switching.lock().unwrap();
        let (want, other) = match arm {
            Arm::In => (&self.cfg.scope_scene, &self.cfg.overhead_scene),
            Arm::Parked => (&self.cfg.overhead_scene, &self.cfg.scope_scene),
        };
        let scene = self.stage.scene().unwrap_or_default();
        if scene == other.as_str() {
            match self.stage.switch(want.as_str()) {
                Ok(()) => info!("arm {}: {scene} -> {want}", arm.as_str()),
                Err(e) => info!("arm {}: {scene} -> {want} FAILED: {e}", arm.as_str()),
            }
        } else {
            info!("arm {}: scene is `{scene}`, leaving it alone", arm.as_str());
        }
    }

    /// A window got focus. Switches when it's a change of app that means something; returns
    /// the scene it switched to.
    pub fn focus(&self, resource_class: &str, desktop_file: &str) -> Option<String> {
        let target = self
            .focus
            .lock()
            .unwrap()
            .feed(resource_class, desktop_file)?;
        let who = if resource_class.is_empty() {
            desktop_file
        } else {
            resource_class
        };
        let _one = self.switching.lock().unwrap();
        let want = match target {
            Target::Scene(s) => s,
            Target::Camera => self.camera(),
        };
        let scene = self.stage.scene().unwrap_or_default();
        if scene == want.as_str() {
            return None;
        }
        match self.stage.switch(want.as_str()) {
            Ok(()) => {
                info!("focus {who}: {scene} -> {want}");
                Some(want.to_string())
            }
            Err(e) => {
                info!("focus {who}: {scene} -> {want} FAILED: {e}");
                None
            }
        }
    }

    /// Reads the references again after they changed, and starts the decider over so it
    /// takes a fresh baseline instead of acting on old news.
    fn reload(&self) -> Option<Limits> {
        let marks = self.refs.marks(self.cfg.mat);
        let lim = limits(&marks);
        let mut w = self.watch.lock().unwrap();
        w.marks = marks;
        w.limits = lim;
        w.decider = Decider::new(self.cfg.hold);
        lim
    }

    fn describe(&self) -> Value {
        let w = self.watch.lock().unwrap();
        let refs = |m: &[(f64, f64)]| -> Vec<Value> {
            m.iter()
                .map(|(white, blue)| json!({ "white": white, "blue": blue }))
                .collect()
        };
        json!({
            "source": self.cfg.source,
            "scope_scene": self.cfg.scope_scene,
            "overhead_scene": self.cfg.overhead_scene,
            "references": { "in": refs(&w.marks.arm_in), "parked": refs(&w.marks.parked) },
            "limits": w.limits.map(|l| json!({
                "in_white": l.in_white,
                "parked_white": l.parked_white,
                "blue_floor": l.blue_floor,
            })),
            "calibrated": w.limits.is_some(),
            "arm": w.arm.map(Arm::as_str),
            "frozen": w.same >= STALE,
        })
    }
}

impl castwright_api::auto_switch::AutoSwitch for Switcher {
    fn status(&self) -> Result<Value, String> {
        let mut out = self.describe();
        out["scene"] = json!(self.stage.scene());
        match self.stage.look() {
            Ok(rgb) => {
                let (white, blue) = measure(&rgb, LOOK.0, LOOK.1, self.cfg.mat);
                let lim = self.watch.lock().unwrap().limits;
                out["white"] = json!(white);
                out["blue"] = json!(blue);
                out["sees"] = json!(classify(white, blue, lim.as_ref()).map(Arm::as_str));
            }
            Err(e) => out["look_error"] = json!(e),
        }
        Ok(out)
    }

    fn calibrate(&self, position: &str) -> Result<Value, String> {
        let arm = Arm::parse(position).ok_or("position is in or parked")?;
        let rgb = self
            .stage
            .look()
            .map_err(|e| format!("no picture from `{}`: {e}", self.cfg.source))?;
        let path = self.refs.save(arm, &rgb)?;
        let lim = self.reload();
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
        let arm = Arm::parse(position).ok_or("position is in or parked")?;
        let removed = self.refs.forget(arm);
        self.reload();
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

    fn apps() -> BTreeMap<String, Id> {
        [
            ("org.sigrok.PulseView", "logic"),
            ("openboardview", "board"),
            ("burnwright", "chip"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), Id::new(v)))
        .collect()
    }

    #[test]
    fn focus_maps_apps_once_per_change() {
        let mut f = Focus::new(apps(), "BenchHud");
        let scene = |s: &str| Some(Target::Scene(Id::new(s)));
        assert_eq!(f.feed("org.sigrok.pulseview", ""), scene("logic"));
        assert_eq!(f.feed("org.sigrok.pulseview", ""), None, "same app again");
        assert_eq!(f.feed("benchhud", ""), Some(Target::Camera));
        // The desktop file name counts too.
        assert_eq!(f.feed("OpenBoardView-bin", "openboardview"), scene("board"));
        // Another app: nothing, but it's the new last app.
        assert_eq!(f.feed("konsole", "org.kde.konsole"), None);
        assert_eq!(f.feed("org.sigrok.pulseview", ""), scene("logic"));
        assert_eq!(f.feed("", ""), None);
        assert_eq!(f.feed("", "burnwright"), scene("chip"));
    }

    /// A stage with a scene on program, the look it's showing, and the switches it made.
    struct Fake {
        scene: Mutex<String>,
        look: Mutex<Option<Vec<u8>>>,
        switches: Mutex<Vec<String>>,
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
        fn switch(&self, scene: &str) -> Result<(), String> {
            *self.scene.lock().unwrap() = scene.into();
            self.switches.lock().unwrap().push(scene.into());
            Ok(())
        }
    }

    fn cfg() -> AutoSwitchConfig {
        AutoSwitchConfig {
            source: Id::new("mevo"),
            scope_scene: Id::new("scope"),
            overhead_scene: Id::new("overhead"),
            mat: MAT,
            interval_ms: 1000,
            hold: 3,
            hud: "benchhud".into(),
            apps: apps(),
        }
    }

    fn rig(dir: &Path) -> (Arc<Fake>, Switcher) {
        let fake = Arc::new(Fake {
            scene: Mutex::new("overhead".into()),
            look: Mutex::new(Some(look(0.0, 0))),
            switches: Mutex::default(),
        });
        let s = Switcher::new(cfg(), Refs::new(dir.to_path_buf()), fake.clone());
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

    #[test]
    fn calibrated_arm_switches_cameras_and_leaves_other_scenes_alone() {
        let dir = tempdir("arm");
        let (fake, s) = rig(&dir);
        // Not calibrated: nothing happens.
        show(&fake, &s, 0.6, 5);
        assert!(!s.calibrated());
        assert!(fake.switches.lock().unwrap().is_empty());
        // Calibrate parked, then in.
        *fake.look.lock().unwrap() = Some(look(0.0, 0));
        s.calibrate("parked").unwrap();
        *fake.look.lock().unwrap() = Some(look(0.5, 0));
        let st = s.calibrate("in").unwrap();
        assert_eq!(st["calibrated"], true, "{st}");
        assert_eq!(st["references"]["in"].as_array().unwrap().len(), 1);
        // The arm parked: the baseline.
        assert_eq!(show(&fake, &s, 0.0, 3), [None, None, None]);
        // Swung in: after three looks, overhead → scope.
        assert_eq!(show(&fake, &s, 0.5, 3), [None, None, Some(Arm::In)]);
        assert_eq!(*fake.switches.lock().unwrap(), ["scope"]);
        assert_eq!(s.camera(), Id::new("scope"));
        // A scene picked by hand isn't fought.
        *fake.scene.lock().unwrap() = "logic".into();
        assert_eq!(show(&fake, &s, 0.0, 3), [None, None, Some(Arm::Parked)]);
        assert_eq!(*fake.switches.lock().unwrap(), ["scope"]);
        assert_eq!(&*fake.scene.lock().unwrap(), "logic");
        // Forgetting a position stops the arm.
        let st = s.forget("in").unwrap();
        assert_eq!(st["removed"], 1);
        assert!(!s.calibrated());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_frozen_picture_holds_off() {
        let dir = tempdir("stale");
        let fake = Arc::new(Fake {
            scene: Mutex::new("overhead".into()),
            look: Mutex::new(Some(look(0.0, 0))),
            switches: Mutex::default(),
        });
        // A hold longer than STALE, so a frozen picture can't confirm a change on its own.
        let s = Switcher::new(
            AutoSwitchConfig {
                hold: STALE + 10,
                ..cfg()
            },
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
        assert!(fake.switches.lock().unwrap().is_empty());
        assert_eq!(s.status().unwrap()["frozen"], true);
        // The picture moves again: the arm counts.
        let moved = show(&fake, &s, 0.5, STALE + 15);
        assert!(moved.contains(&Some(Arm::In)), "{moved:?}");
        assert_eq!(*fake.switches.lock().unwrap(), ["scope"]);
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
        assert_eq!(s.camera(), Id::new("scope"));
        s.focus("burnwright", "");
        assert_eq!(s.focus("benchhud", ""), Some("scope".into()));
        let _ = std::fs::remove_dir_all(&dir);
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
