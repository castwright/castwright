// SPDX-License-Identifier: AGPL-3.0-or-later
//! The program's scenes, shared by the wgpu compositor (`wgpu_compositor`) and the API: where
//! each source sits on the canvas ([`Placement`]), every scene's layers merged into one plan of
//! deduplicated layers ([`PadPlan`]), and the scene switch with its fades ([`ProgramControl`]).
//!
//! Sources stay in their own pipelines or processes (Phase 0 R4: shared pipelines share fate);
//! the compositor reads each one's latest frame, so a dead source just stops updating its layer.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// One source placed on the canvas. Zero width/height means the source's own size.
#[derive(Debug, Clone, PartialEq)]
pub struct Placement {
    pub source: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub alpha: f64,
    /// The source has an alpha channel (browser pages, images, colours, windows): upload as
    /// BGRA. Cameras stay NV12.
    pub transparent: bool,
    /// Pixels trimmed off each edge of the source first: left, top, right, bottom.
    pub crop: [u32; 4],
    /// An image whose alpha cuts the layer's shape (a rounded picture-in-picture), stretched
    /// to the layer. Needs an explicit width and height.
    pub mask: Option<PathBuf>,
    /// Colour adjustment applied on the GPU.
    pub color: Option<ColorAdjust>,
    /// Chroma key, sharpen and LUT: drawn by the wgpu compositor only.
    pub effects: Effects,
    /// Clockwise rotation in degrees (0, 90, 180, 270), after the crop.
    pub rotation: u16,
    /// Fit the source inside the box, keeping its aspect ratio, pinned at these fractions of
    /// the spare room (0.5, 0.5 = centred). `None` stretches it to the box.
    pub contain: Option<(f32, f32)>,
    /// What the layer shows while its source is offline.
    pub fallback: Option<LayerFallback>,
}

/// What a layer shows while its source is offline (§2.19), and when.
#[derive(Debug, Clone, PartialEq)]
pub struct LayerFallback {
    /// Tried in order: a source that's offline too is passed over for the next.
    pub chain: Vec<FallbackShow>,
    /// How long the source is offline before the fallback starts to fade in.
    pub grace: Duration,
    /// How long the fade in (and back out) takes.
    pub fade: Duration,
}

/// One thing a fallback can show.
#[derive(Debug, Clone, PartialEq)]
pub enum FallbackShow {
    /// A slate image, stretched (or fitted, for a `contain` layer) to the layer.
    Image(PathBuf),
    /// A solid colour filling the layer: straight RGBA.
    Color([u8; 4]),
    /// Another source's picture, in the layer's place.
    Source(String),
}

/// How far a layer's fallback has faded in, 0 (not shown) to 1 (fully shown). Pure timing:
/// fed whether the source is offline and the time, frame by frame.
///
/// The fallback waits out the grace period, then fades in; it fades back out as soon as the
/// source returns, from wherever it had got to. A source that's back before the grace period
/// is over never shows it.
#[derive(Debug, Clone, Default)]
pub struct FallbackFade {
    /// When the source went offline, while it is.
    offline_since: Option<Instant>,
    level: f64,
    last: Option<Instant>,
}

impl FallbackFade {
    /// The fallback's level at `now`, with the source `offline` or not.
    pub fn step(&mut self, offline: bool, now: Instant, grace: Duration, fade: Duration) -> f64 {
        let dt = self
            .last
            .map_or(Duration::ZERO, |t| now.saturating_duration_since(t));
        self.last = Some(now);
        let (target, dt) = if offline {
            let since = *self.offline_since.get_or_insert(now);
            match now.saturating_duration_since(since).checked_sub(grace) {
                // Fading in only since the grace period ran out, not since the last frame.
                Some(past) => (1.0, dt.min(past)),
                None => (0.0, dt),
            }
        } else {
            self.offline_since = None;
            (0.0, dt)
        };
        if fade.is_zero() {
            self.level = target;
        } else {
            let step = dt.as_secs_f64() / fade.as_secs_f64();
            self.level = if target > self.level {
                (self.level + step).min(target)
            } else {
                (self.level - step).max(target)
            };
        }
        self.level
    }
}

impl Placement {
    /// Where a `contain` layer lands for a `width`×`height` source: x, y, width, height.
    /// `None` for a stretched layer or one without a box.
    pub fn fitted(&self, width: u32, height: u32) -> Option<(i32, i32, i32, i32)> {
        let (ax, ay) = self.contain?;
        if self.width <= 0 || self.height <= 0 {
            return None;
        }
        let [cl, ct, cr, cb] = self.crop;
        let (w, h) = (
            width.saturating_sub(cl + cr) as f32,
            height.saturating_sub(ct + cb) as f32,
        );
        if w == 0.0 || h == 0.0 {
            return None;
        }
        let (w, h) = if self.rotation % 180 == 90 {
            (h, w)
        } else {
            (w, h)
        };
        let (bw, bh) = (self.width as f32, self.height as f32);
        let scale = (bw / w).min(bh / h);
        let (fw, fh) = ((w * scale).round(), (h * scale).round());
        Some((
            self.x + ((bw - fw) * ax).round() as i32,
            self.y + ((bh - fh) * ay).round() as i32,
            fw as i32,
            fh as i32,
        ))
    }
}

/// A layer's filters beyond crop, colour and mask.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Effects {
    /// Unsharp-mask amount; 0 is off.
    pub sharpen: f32,
    pub key: Option<KeySettings>,
    /// A `.cube` or OBS-layout PNG LUT, and how much of it to blend in.
    pub lut: Option<(PathBuf, f32)>,
}

impl Effects {
    pub fn is_empty(&self) -> bool {
        self.sharpen <= 0.0 && self.key.is_none() && self.lut.is_none()
    }
}

/// A chroma key: the screen's colour (0–1 RGB) and how far around it keys out.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct KeySettings {
    pub color: [f32; 3],
    pub similarity: f32,
    pub smoothness: f32,
    pub spill: f32,
}

/// A layer's colour adjustment. Neutral: multiply 1, brightness 0, contrast 1, saturation 1.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ColorAdjust {
    pub multiply: [f32; 3],
    pub brightness: f32,
    pub contrast: f32,
    pub saturation: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Canvas {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

// ---- Scenes on one compositor -----------------------------------------------------------
//
// Every scene's layers share one pipeline: the pads are the union of all scenes' placements
// (identical placements share a pad, so the overlays that sit in every BENCH scene cost one
// pad). Switching scenes changes pad alpha and z-order on the running pipeline — nothing is
// rebuilt, so a switch can't glitch a source.

/// One scene's layers, bottom to top.
#[derive(Debug, Clone)]
pub struct SceneLayers {
    pub id: String,
    pub layers: Vec<Placement>,
    /// Which of the scene's items each layer belongs to (a nested scene's layers share its
    /// item). Empty: each layer is its own item.
    pub items: Vec<usize>,
    /// Items hidden at start. Their layers get pads, so they can be shown while running.
    pub hidden: Vec<usize>,
}

impl SceneLayers {
    /// A scene whose layers are its items, all shown.
    pub fn new(id: impl Into<String>, layers: Vec<Placement>) -> Self {
        Self {
            id: id.into(),
            layers,
            items: Vec::new(),
            hidden: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Transition {
    Cut,
    Fade(Duration),
}

/// Pads (deduplicated placements) and, per scene, which pads it shows in which order.
#[derive(Debug, Clone, PartialEq)]
pub struct PadPlan {
    pub pads: Vec<Placement>,
    pub scenes: Vec<(String, Vec<usize>)>,
    /// Per scene, the item each of its pad entries belongs to.
    pub items: Vec<Vec<usize>>,
    /// (scene, item) pairs hidden at start.
    pub hidden: BTreeSet<(usize, usize)>,
}

impl PadPlan {
    pub fn new(scenes: &[SceneLayers]) -> Self {
        let scenes_in = scenes;
        let mut pads: Vec<Placement> = Vec::new();
        let scenes = scenes
            .iter()
            .map(|s| {
                let order = s
                    .layers
                    .iter()
                    .map(|l| match pads.iter().position(|p| p == l) {
                        Some(i) => i,
                        None => {
                            pads.push(l.clone());
                            pads.len() - 1
                        }
                    })
                    .collect();
                (s.id.clone(), order)
            })
            .collect();
        let items = scenes_in
            .iter()
            .map(|s| {
                if s.items.len() == s.layers.len() {
                    s.items.clone()
                } else {
                    (0..s.layers.len()).collect()
                }
            })
            .collect();
        let hidden = scenes_in
            .iter()
            .enumerate()
            .flat_map(|(i, s)| s.hidden.iter().map(move |&item| (i, item)))
            .collect();
        Self {
            pads,
            scenes,
            items,
            hidden,
        }
    }

    pub fn scene_index(&self, id: &str) -> Option<usize> {
        self.scenes.iter().position(|(s, _)| s == id)
    }

    /// Each pad's alpha and z-order with `current` on program, mid-way (`progress` 0..1) through a
    /// fade from `from`, if any. Pads shown in both scenes stay solid through the fade.
    pub fn pad_state(&self, current: usize, from: Option<(usize, f64)>) -> Vec<(f64, u32)> {
        self.pad_state_hiding(current, from, &self.hidden)
    }

    /// [`Self::pad_state`] with `hidden` (scene, item) pairs left out.
    pub fn pad_state_hiding(
        &self,
        current: usize,
        from: Option<(usize, f64)>,
        hidden: &BTreeSet<(usize, usize)>,
    ) -> Vec<(f64, u32)> {
        let rank = |scene: usize, pad: usize| {
            self.scenes[scene]
                .1
                .iter()
                .zip(&self.items[scene])
                .position(|(&p, &item)| p == pad && !hidden.contains(&(scene, item)))
        };
        (0..self.pads.len())
            .map(|pad| {
                let full = self.pads[pad].alpha;
                let in_new = rank(current, pad);
                let in_old = from.and_then(|(s, _)| rank(s, pad));
                let alpha = match (in_old, in_new, from) {
                    (_, Some(_), None) => full,
                    (Some(_), Some(_), Some(_)) => full,
                    (None, Some(_), Some((_, p))) => full * p,
                    (Some(_), None, Some((_, p))) => full * (1.0 - p),
                    _ => 0.0,
                };
                // The incoming scene's order wins; fading-out layers sit just below it.
                let z = match (in_new, in_old) {
                    (Some(r), _) => 1000 + r as u32,
                    (None, Some(r)) => 1 + r as u32,
                    _ => 1,
                };
                (alpha, z)
            })
            .collect()
    }
}

/// Switches the program scene. Shared between the compositor and the API.
///
/// Lock order: `state`, then `plan`, then `hidden`.
pub struct ProgramControl {
    plan: std::sync::RwLock<Arc<PadPlan>>,
    state: std::sync::Mutex<SwitchState>,
    /// (scene, item) pairs hidden now.
    hidden: std::sync::Mutex<BTreeSet<(usize, usize)>>,
    /// Sources that are offline now, from the supervisor: their layers' fallbacks show.
    offline: std::sync::RwLock<Arc<BTreeSet<String>>>,
}

#[derive(Clone, Copy)]
struct SwitchState {
    current: usize,
    fade: Option<(usize, Instant, Duration)>,
}

impl ProgramControl {
    pub fn new(plan: PadPlan, start: usize) -> Self {
        Self {
            hidden: std::sync::Mutex::new(plan.hidden.clone()),
            plan: std::sync::RwLock::new(Arc::new(plan)),
            state: std::sync::Mutex::new(SwitchState {
                current: start,
                fade: None,
            }),
            offline: Default::default(),
        }
    }

    /// Say which sources are offline now. The supervisor's view, sent every tick.
    pub fn set_offline(&self, sources: BTreeSet<String>) {
        let mut o = self.offline.write().unwrap();
        if **o != sources {
            *o = Arc::new(sources);
        }
    }

    /// The sources offline now.
    pub fn offline(&self) -> Arc<BTreeSet<String>> {
        self.offline.read().unwrap().clone()
    }

    fn scene_index(&self, scene: &str) -> Option<usize> {
        self.plan().scene_index(scene)
    }

    /// Whether item `item` of `scene` is shown. `None`: no such scene.
    pub fn item_shown(&self, scene: &str, item: usize) -> Option<bool> {
        let s = self.scene_index(scene)?;
        Some(!self.hidden.lock().unwrap().contains(&(s, item)))
    }

    /// Show or hide item `item` of `scene`; it takes effect on the next frame, as a cut.
    pub fn set_item_shown(&self, scene: &str, item: usize, shown: bool) -> Result<(), String> {
        let s = self
            .scene_index(scene)
            .ok_or_else(|| format!("no scene `{scene}`"))?;
        let mut hidden = self.hidden.lock().unwrap();
        if shown {
            hidden.remove(&(s, item));
        } else {
            hidden.insert((s, item));
        }
        Ok(())
    }

    /// The plan in use now. A [`Self::replace_plan`] swaps in a new one.
    pub fn plan(&self) -> Arc<PadPlan> {
        self.plan.read().unwrap().clone()
    }

    /// Swap in a new plan (scenes edited while running). The scene on program stays on, by
    /// id, and a fade in progress finishes as a cut. Items hidden at runtime go back to what
    /// the new plan says. Refused if the scene on program isn't in it.
    pub fn replace_plan(&self, plan: PadPlan) -> Result<(), String> {
        let mut st = self.state.lock().unwrap();
        let mut current = self.plan.write().unwrap();
        let on = &current.scenes[st.current].0;
        let index = plan
            .scene_index(on)
            .ok_or_else(|| format!("scene `{on}` is on program"))?;
        *st = SwitchState {
            current: index,
            fade: None,
        };
        *self.hidden.lock().unwrap() = plan.hidden.clone();
        *current = Arc::new(plan);
        Ok(())
    }

    /// Replace the plan and cut to `scene` in it: a profile switch, where the scene on program
    /// may not exist in the new plan.
    pub fn replace_plan_at(&self, plan: PadPlan, scene: &str) -> Result<(), String> {
        let mut st = self.state.lock().unwrap();
        let mut current = self.plan.write().unwrap();
        let index = plan
            .scene_index(scene)
            .ok_or_else(|| format!("no scene `{scene}` to start on"))?;
        *st = SwitchState {
            current: index,
            fade: None,
        };
        *self.hidden.lock().unwrap() = plan.hidden.clone();
        *current = Arc::new(plan);
        Ok(())
    }

    /// Put `scene` on program.
    pub fn switch(&self, scene: &str, transition: Transition) -> Result<(), String> {
        let mut st = self.state.lock().unwrap();
        let next = self
            .scene_index(scene)
            .ok_or_else(|| format!("no scene `{scene}`"))?;
        if next == st.current {
            return Ok(());
        }
        st.fade = match transition {
            Transition::Fade(d) if !d.is_zero() => Some((st.current, Instant::now(), d)),
            _ => None,
        };
        st.current = next;
        Ok(())
    }

    /// The scene on program.
    pub fn current(&self) -> String {
        let st = self.state.lock().unwrap();
        self.plan().scenes[st.current].0.clone()
    }

    /// Every scene, in config order.
    pub fn scenes(&self) -> Vec<String> {
        self.plan()
            .scenes
            .iter()
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// The scenes being shown at `now`: the one on program and, mid-fade, the one fading out.
    pub fn showing(&self, now: Instant) -> Vec<String> {
        let st = *self.state.lock().unwrap();
        let plan = self.plan();
        let mut out = vec![plan.scenes[st.current].0.clone()];
        if let Some((from, start, dur)) = st.fade
            && now.duration_since(start) < dur
        {
            out.push(plan.scenes[from].0.clone());
        }
        out
    }

    /// Pad alphas and z-orders right now.
    pub fn pad_state(&self, now: Instant) -> Vec<(f64, u32)> {
        self.frame_state(now).1
    }

    /// The plan and, for each of its pads, the alpha and z-order right now: read together,
    /// so they always match.
    pub fn frame_state(&self, now: Instant) -> (Arc<PadPlan>, Vec<(f64, u32)>) {
        let mut st = self.state.lock().unwrap();
        let from = st.fade.and_then(|(from, start, dur)| {
            let p = now.duration_since(start).as_secs_f64() / dur.as_secs_f64();
            (p < 1.0).then_some((from, p))
        });
        if from.is_none() {
            st.fade = None;
        }
        let plan = self.plan();
        let state = plan.pad_state_hiding(st.current, from, &self.hidden.lock().unwrap());
        (plan, state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layer(
        source: &str,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        alpha: f64,
        transparent: bool,
    ) -> Placement {
        Placement {
            source: source.into(),
            x,
            y,
            width: w,
            height: h,
            alpha,
            transparent,
            crop: [0; 4],
            mask: None,
            color: None,
            effects: Effects::default(),
            rotation: 0,
            contain: None,
            fallback: None,
        }
    }

    #[test]
    fn contain_fits_inside_the_box_at_its_anchor() {
        // OBS "scale to inner bounds", 1050×895 box pinned top-left, a 1920×1080 window.
        let mut w = layer("terminal", 870, 185, 1050, 895, 1.0, true);
        w.contain = Some((0.0, 0.0));
        assert_eq!(w.fitted(1920, 1080), Some((870, 185, 1050, 591)));
        // Centred, cropped 35 off the top: 1920×1045 into a full-canvas box.
        w = layer("boardview", 0, 0, 1920, 1080, 1.0, true);
        w.contain = Some((0.5, 0.5));
        w.crop = [0, 35, 0, 0];
        assert_eq!(w.fitted(1920, 1080), Some((0, 18, 1920, 1045)));
        // A quarter turn swaps the source's sides.
        w = layer("phone", 0, 0, 1920, 1080, 1.0, false);
        w.contain = Some((0.5, 0.5));
        w.rotation = 90;
        assert_eq!(w.fitted(1280, 720), Some((656, 0, 608, 1080)));
        w.contain = None;
        assert_eq!(w.fitted(1280, 720), None, "stretched layers keep their box");
    }

    fn bench_scenes() -> Vec<SceneLayers> {
        let meter = layer("hud-meter", 1543, 0, 377, 200, 1.0, true);
        vec![
            SceneLayers::new(
                "scope",
                vec![
                    layer("benchhud", 0, 0, 1920, 1080, 1.0, false),
                    meter.clone(),
                ],
            ),
            SceneLayers::new(
                "overhead",
                vec![layer("mevo", 0, 0, 1920, 1080, 1.0, false), meter],
            ),
        ]
    }

    #[test]
    fn shared_overlays_share_a_pad() {
        let plan = PadPlan::new(&bench_scenes());
        assert_eq!(plan.pads.len(), 3, "benchhud, meter, mevo — the meter once");
        assert_eq!(
            plan.scenes,
            vec![
                ("scope".into(), vec![0, 1]),
                ("overhead".into(), vec![2, 1])
            ]
        );
    }

    #[test]
    fn a_cut_shows_only_the_new_scene_in_its_order() {
        let plan = PadPlan::new(&bench_scenes());
        let st = plan.pad_state(1, None);
        assert_eq!(st[0].0, 0.0, "benchhud hidden");
        assert_eq!(st[2].0, 1.0, "mevo shown");
        assert!(
            st[1].0 == 1.0 && st[1].1 > st[2].1,
            "meter shown, above mevo"
        );
    }

    #[test]
    fn a_fade_crosses_over_and_keeps_shared_layers_solid() {
        let plan = PadPlan::new(&bench_scenes());
        let st = plan.pad_state(1, Some((0, 0.25)));
        assert_eq!(st[0].0, 0.75, "outgoing benchhud fading out");
        assert_eq!(st[2].0, 0.25, "incoming mevo fading in");
        assert_eq!(st[1].0, 1.0, "the meter is in both: no dip");
    }

    #[test]
    fn control_switches_by_name_and_finishes_fades() {
        let ctl = ProgramControl::new(PadPlan::new(&bench_scenes()), 0);
        assert_eq!(ctl.current(), "scope");
        assert!(ctl.switch("nope", Transition::Cut).is_err());
        ctl.switch("overhead", Transition::Fade(Duration::from_millis(50)))
            .unwrap();
        assert_eq!(ctl.current(), "overhead");
        let mid = ctl.pad_state(Instant::now());
        assert!(mid[0].0 > 0.0, "still fading: {mid:?}");
        std::thread::sleep(Duration::from_millis(80));
        let done = ctl.pad_state(Instant::now());
        assert_eq!((done[0].0, done[2].0), (0.0, 1.0));
        assert_eq!(ctl.scenes(), ["scope", "overhead"]);
    }

    #[test]
    fn a_new_plan_keeps_the_scene_on_program_by_id() {
        let ctl = ProgramControl::new(PadPlan::new(&bench_scenes()), 1);
        let mut edited = bench_scenes();
        edited.reverse();
        edited[0]
            .layers
            .push(layer("logo", 10, 10, 100, 100, 1.0, true));
        let before = ctl.plan();
        ctl.replace_plan(PadPlan::new(&edited)).unwrap();
        assert!(!Arc::ptr_eq(&before, &ctl.plan()));
        assert_eq!(ctl.current(), "overhead");
        assert_eq!(ctl.scenes(), ["overhead", "scope"]);
        let (plan, state) = ctl.frame_state(Instant::now());
        assert_eq!(state.len(), plan.pads.len());
        let logo = plan.pads.iter().position(|p| p.source == "logo").unwrap();
        assert_eq!(state[logo].0, 1.0, "the new layer shows at once");

        ctl.set_item_shown("overhead", 0, false).unwrap();
        ctl.replace_plan(PadPlan::new(&edited)).unwrap();
        assert_eq!(
            ctl.item_shown("overhead", 0),
            Some(true),
            "back to the plan's"
        );

        let without: Vec<_> = edited.into_iter().filter(|s| s.id != "overhead").collect();
        assert!(ctl.replace_plan(PadPlan::new(&without)).is_err());
        assert_eq!(ctl.current(), "overhead");
    }

    #[test]
    fn hiding_an_item_hides_it_in_that_scene_only() {
        let ctl = ProgramControl::new(PadPlan::new(&bench_scenes()), 1);
        assert_eq!(ctl.item_shown("overhead", 1), Some(true));
        // The meter is item 1 of overhead and of scope, on one shared pad.
        ctl.set_item_shown("overhead", 1, false).unwrap();
        assert_eq!(ctl.item_shown("overhead", 1), Some(false));
        assert_eq!(ctl.item_shown("scope", 1), Some(true));
        let st = ctl.pad_state(Instant::now());
        assert_eq!((st[2].0, st[1].0), (1.0, 0.0), "mevo shown, meter hidden");
        ctl.switch("scope", Transition::Cut).unwrap();
        assert_eq!(ctl.pad_state(Instant::now())[1].0, 1.0, "still on in scope");
        ctl.set_item_shown("overhead", 1, true).unwrap();
        ctl.switch("overhead", Transition::Cut).unwrap();
        assert_eq!(ctl.pad_state(Instant::now())[1].0, 1.0, "shown again");
        assert!(ctl.set_item_shown("nope", 0, true).is_err());
        assert_eq!(ctl.item_shown("nope", 0), None);
    }

    #[test]
    fn items_hidden_at_start_have_pads_but_stay_dark() {
        let mut scenes = bench_scenes();
        scenes[1].hidden = vec![1];
        let plan = PadPlan::new(&scenes);
        assert_eq!(plan.pads.len(), 3, "the hidden meter still has its pad");
        let ctl = ProgramControl::new(plan, 1);
        assert_eq!(ctl.pad_state(Instant::now())[1].0, 0.0);
        ctl.set_item_shown("overhead", 1, true).unwrap();
        assert_eq!(ctl.pad_state(Instant::now())[1].0, 1.0);
    }

    #[test]
    fn a_nested_scenes_layers_go_with_its_item() {
        // Item 0 is a nested scene holding two layers; item 1 a logo.
        let scenes = [SceneLayers {
            id: "s".into(),
            layers: vec![
                layer("bg", 0, 0, 1920, 1080, 1.0, false),
                layer("cam", 0, 0, 640, 360, 1.0, false),
                layer("logo", 0, 0, 100, 100, 1.0, true),
            ],
            items: vec![0, 0, 1],
            hidden: vec![],
        }];
        let ctl = ProgramControl::new(PadPlan::new(&scenes), 0);
        ctl.set_item_shown("s", 0, false).unwrap();
        let st = ctl.pad_state(Instant::now());
        assert_eq!((st[0].0, st[1].0, st[2].0), (0.0, 0.0, 1.0));
    }

    #[test]
    fn showing_covers_both_scenes_during_a_fade() {
        let ctl = ProgramControl::new(PadPlan::new(&bench_scenes()), 0);
        assert_eq!(ctl.showing(Instant::now()), ["scope"]);
        ctl.switch("overhead", Transition::Fade(Duration::from_millis(50)))
            .unwrap();
        assert_eq!(ctl.showing(Instant::now()), ["overhead", "scope"]);
        let later = Instant::now() + Duration::from_millis(80);
        assert_eq!(ctl.showing(later), ["overhead"]);
        ctl.switch("scope", Transition::Cut).unwrap();
        assert_eq!(ctl.showing(Instant::now()), ["scope"]);
    }

    /// Steps a fade every 100 ms through `offline` (one flag per step), returning the levels.
    fn levels(offline: &[bool], grace_ms: u64, fade_ms: u64) -> Vec<f64> {
        let t0 = Instant::now();
        let mut f = FallbackFade::default();
        offline
            .iter()
            .enumerate()
            .map(|(i, &o)| {
                let now = t0 + Duration::from_millis(100 * i as u64);
                let l = f.step(
                    o,
                    now,
                    Duration::from_millis(grace_ms),
                    Duration::from_millis(fade_ms),
                );
                (l * 100.0).round() / 100.0
            })
            .collect()
    }

    #[test]
    fn a_blip_shorter_than_the_grace_period_never_shows_the_fallback() {
        let mut steps = vec![false; 2];
        steps.extend([true; 10]); // offline for 1 s
        steps.extend([false; 10]);
        assert!(levels(&steps, 2000, 500).iter().all(|&l| l == 0.0));
    }

    #[test]
    fn the_fallback_fades_in_after_the_grace_period_and_out_when_the_source_returns() {
        // Offline at step 0; grace 1 s (step 10), fade 0.5 s (in by step 15).
        let mut steps = vec![true; 20];
        steps.extend([false; 8]);
        let l = levels(&steps, 1000, 500);
        assert_eq!(&l[..11], &[0.0; 11]);
        assert_eq!(&l[11..16], &[0.2, 0.4, 0.6, 0.8, 1.0]);
        assert_eq!(&l[16..20], &[1.0; 4]);
        assert_eq!(&l[20..26], &[0.8, 0.6, 0.4, 0.2, 0.0, 0.0]);
    }

    #[test]
    fn a_source_back_mid_fade_fades_out_from_where_it_got_to() {
        let mut steps = vec![true; 13]; // fades in to 0.4 by step 12
        steps.extend([false; 4]);
        let l = levels(&steps, 1000, 500);
        assert_eq!(&l[12..], &[0.4, 0.2, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn going_offline_again_starts_the_grace_period_over() {
        let mut steps = vec![true; 8];
        steps.push(false);
        steps.extend([true; 8]); // 0.8 s + 0.8 s offline, never 1 s in a row
        assert!(levels(&steps, 1000, 500).iter().all(|&l| l == 0.0));
    }

    #[test]
    fn no_fade_is_a_cut_and_no_grace_shows_it_at_once() {
        assert_eq!(levels(&[true, true, false], 0, 0), [1.0, 1.0, 0.0]);
    }

    #[test]
    fn the_offline_set_is_shared_with_the_compositor() {
        let c = ProgramControl::new(PadPlan::new(&[SceneLayers::new("a", vec![])]), 0);
        assert!(c.offline().is_empty());
        let before = c.offline();
        c.set_offline(["cam".to_string()].into());
        assert!(c.offline().contains("cam"));
        assert!(!Arc::ptr_eq(&before, &c.offline()));
        // The same set again keeps the same Arc: nothing changed.
        let same = c.offline();
        c.set_offline(["cam".to_string()].into());
        assert!(Arc::ptr_eq(&same, &c.offline()));
    }
}
