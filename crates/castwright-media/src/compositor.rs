// SPDX-License-Identifier: AGPL-3.0-or-later
//! The program compositor: one pipeline that lays every source of the program scene onto the
//! canvas. OpenGL `glvideomixer` (headless EGL) where available, the software `compositor`
//! elsewhere; the wgpu compositor replaces both in Phase 2. Not `vacompositor`: on radeonsi it
//! ignores per-pixel alpha, so overlays and logos came out on black boxes.
//!
//! Sources stay in their own pipelines (Phase 0 R4: shared pipelines share fate). A pusher
//! thread copies each source's latest frame into the compositor's `appsrc` for it once per
//! canvas frame — so a 15 fps loopback feed or a static logo repeats its last frame instead of
//! stalling the canvas, and a dead source just stops updating its layer. A black background
//! source drives the canvas clock, so the program keeps rolling with every source gone.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use castwright_core::frame_shm::FrameReader;
use castwright_core::unit::{Unit, UnitHealth};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use crate::MediaCaps;
use crate::frames::{FrameRegistry, FrameSource, Mailbox};
use crate::pipeline::PipelineUnit;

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

    /// The largest size worth uploading for this layer: its box, rounded up to even sides
    /// (NV12). `None` when the size is only known at run time — natural size, a `contain` fit
    /// or a rotation.
    fn upload_bound(&self) -> Option<(i32, i32)> {
        (self.width > 0 && self.height > 0 && self.contain.is_none() && self.rotation == 0)
            .then(|| ((self.width + 1) & !1, (self.height + 1) & !1))
    }

    /// The `video-direction` for this layer's rotation, if it has one.
    fn direction(&self) -> Option<&'static str> {
        match self.rotation {
            90 => Some("90r"),
            180 => Some("180"),
            270 => Some("90l"),
            _ => None,
        }
    }
}

/// The filters only the wgpu compositor draws.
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

/// GLSL (ES 2.0) for [`ColorAdjust`]: multiply, contrast around mid-grey, brightness, then
/// saturation against Rec. 709 luma. Alpha passes through.
const COLOR_SHADER: &str = "#version 100
#ifdef GL_ES
precision mediump float;
#endif
varying vec2 v_texcoord;
uniform sampler2D tex;
uniform float mul_r;
uniform float mul_g;
uniform float mul_b;
uniform float brightness;
uniform float contrast;
uniform float saturation;
void main () {
  vec4 c = texture2D(tex, v_texcoord);
  vec3 rgb = c.rgb * vec3(mul_r, mul_g, mul_b);
  rgb = (rgb - 0.5) * contrast + 0.5 + brightness;
  float luma = dot(rgb, vec3(0.2126, 0.7152, 0.0722));
  rgb = mix(vec3(luma), rgb, saturation);
  gl_FragColor = vec4(clamp(rgb, 0.0, 1.0), c.a);
}
";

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
    /// The compositor can take a new plan while it runs (wgpu). GL's mixer pads are fixed.
    replannable: AtomicBool,
    state: std::sync::Mutex<SwitchState>,
    /// (scene, item) pairs hidden now.
    hidden: std::sync::Mutex<BTreeSet<(usize, usize)>>,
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
            replannable: Default::default(),
            state: std::sync::Mutex::new(SwitchState {
                current: start,
                fade: None,
            }),
        }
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

    /// Let [`Self::replace_plan`] work: the compositor redraws from whatever plan is current.
    pub fn allow_replan(&self) {
        self.replannable.store(true, Ordering::Relaxed);
    }

    /// Swap in a new plan (scenes edited while running). The scene on program stays on, by
    /// id, and a fade in progress finishes as a cut. Items hidden at runtime go back to what
    /// the new plan says. Refused if the scene on program isn't in it.
    pub fn replace_plan(&self, plan: PadPlan) -> Result<(), String> {
        if !self.replannable.load(Ordering::Relaxed) {
            return Err("this compositor takes scene edits on restart".into());
        }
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

pub struct CompositorUnit {
    canvas: Canvas,
    /// One per pad: the union of every scene's placements.
    layers: Vec<Placement>,
    control: Arc<ProgramControl>,
    frames: Arc<FrameRegistry>,
    caps: MediaCaps,
    preview: Option<PathBuf>,
    program: Mailbox,
    /// Sizes encoders take the program at, other than the canvas's: each gets its own
    /// GPU-scaled copy on `scaled_program_channel`.
    encode_sizes: Vec<(u32, u32)>,
    inner: Option<PipelineUnit>,
    pusher: Option<(Arc<AtomicBool>, JoinHandle<()>)>,
}

impl CompositorUnit {
    /// A compositor showing one fixed set of layers.
    pub fn new(
        canvas: Canvas,
        layers: Vec<Placement>,
        frames: Arc<FrameRegistry>,
        caps: MediaCaps,
    ) -> Self {
        let scenes = [SceneLayers::new("program", layers)];
        Self::with_scenes(canvas, &scenes, "program", frames, caps).expect("one scene, named")
    }

    /// A compositor holding every scene, with `start` on program. Switch with
    /// [`ProgramControl::switch`] on [`Self::control`].
    pub fn with_scenes(
        canvas: Canvas,
        scenes: &[SceneLayers],
        start: &str,
        frames: Arc<FrameRegistry>,
        caps: MediaCaps,
    ) -> Result<Self, String> {
        let plan = PadPlan::new(scenes);
        let start = plan
            .scene_index(start)
            .ok_or_else(|| format!("no scene `{start}`"))?;
        Ok(Self {
            canvas,
            layers: plan.pads.clone(),
            control: Arc::new(ProgramControl::new(plan, start)),
            frames,
            caps,
            preview: None,
            encode_sizes: Vec::new(),
            program: Mailbox::default(),
            inner: None,
            pusher: None,
        })
    }

    /// Scene switching, shared with the API. The same handle survives restarts.
    pub fn control(&self) -> Arc<ProgramControl> {
        self.control.clone()
    }

    /// Write a PNG of the program to `path` once a second (a cheap preview for testing).
    pub fn preview_png(mut self, path: impl Into<PathBuf>) -> Self {
        self.preview = Some(path.into());
        self
    }

    /// Also put out the program scaled to each of these sizes, for encoders that don't encode
    /// at the canvas size. Scaling happens here, on the GPU, before the frame is downloaded.
    pub fn encode_sizes(mut self, sizes: impl IntoIterator<Item = (u32, u32)>) -> Self {
        let (w, h) = (self.canvas.width, self.canvas.height);
        for s in sizes {
            if s != (w, h) && s.0 > 0 && s.1 > 0 && !self.encode_sizes.contains(&s) {
                self.encode_sizes.push(s);
            }
        }
        self
    }

    /// The program's latest frame — what the encoders take.
    pub fn program(&self) -> Mailbox {
        self.program.clone()
    }

    pub fn description(&self) -> String {
        let Canvas { width, height, fps } = self.canvas;
        let raw = format!("width={width},height={height},framerate={fps}/1");
        let mut d = String::new();
        if self.caps.gl {
            // OpenGL blending on the GPU (headless EGL). Unlike radeonsi's VA compositing it
            // honours per-pixel alpha, which overlays and logos need.
            d += "glvideomixer name=comp background=black latency=40000000 sink_0::zorder=0 ";
        } else {
            d += "compositor name=comp background=black latency=40000000 sink_0::zorder=0 ";
        }
        let initial = self.control.pad_state(Instant::now());
        for (i, l) in self.layers.iter().enumerate() {
            let pad = i + 1;
            let (alpha, z) = initial[i];
            d += &format!(
                "sink_{pad}::xpos={} sink_{pad}::ypos={} sink_{pad}::alpha={alpha} sink_{pad}::zorder={z} ",
                l.x, l.y
            );
            if l.width > 0 && l.height > 0 {
                d += &format!(
                    "sink_{pad}::width={} sink_{pad}::height={} ",
                    l.width, l.height
                );
            }
        }
        let (out, upload) = if self.caps.gl {
            (
                format!(
                    "video/x-raw(memory:GLMemory),{raw} ! tee name=gl \
                     gl. ! queue max-size-buffers=2 leaky=downstream ! glcolorconvert ! gldownload ! video/x-raw,format=NV12"
                ),
                "glupload ! glcolorconvert",
            )
        } else {
            (
                format!("video/x-raw,{raw} ! videoconvert ! video/x-raw,format=NV12"),
                "videoconvert",
            )
        };
        d += &format!(
            "! {out} ! identity name=cw-tap silent=true ! tee name=program \
             program. ! queue max-size-buffers=2 leaky=downstream ! appsink name=cw-out max-buffers=1 drop=true sync=false \
             program. ! queue max-size-buffers=2 leaky=downstream ! intervideosink sync=false channel={} ",
            crate::output::PROGRAM_VIDEO_CHANNEL
        );
        // Encoder-size copies: scaled before download (GL), so each encoder gets a frame it
        // can take as it is.
        for &(w, h) in &self.encode_sizes {
            let scaled = format!("width={w},height={h},framerate={fps}/1");
            let from = if self.caps.gl {
                format!(
                    "gl. ! queue max-size-buffers=2 leaky=downstream ! glcolorscale \
                     ! video/x-raw(memory:GLMemory),{scaled} ! glcolorconvert ! gldownload"
                )
            } else {
                format!(
                    "program. ! queue max-size-buffers=2 leaky=downstream ! videoscale ! video/x-raw,{scaled}"
                )
            };
            d += &format!(
                "{from} ! video/x-raw,format=NV12 ! intervideosink sync=false channel={} ",
                crate::output::scaled_program_channel(w, h)
            );
        }
        if let Some(png) = &self.preview {
            d += &format!(
                "program. ! queue max-size-buffers=1 leaky=downstream ! videorate drop-only=true ! video/x-raw,framerate=1/1 \
                 ! videoconvert ! video/x-raw,format=RGBA ! pngenc ! multifilesink location=\"{}\" ",
                png.display()
            );
        }
        // The background: black, live, at canvas rate. It drives the canvas clock, so the
        // program keeps rolling with every source gone.
        d += &format!(
            "videotestsrc is-live=true pattern=black ! video/x-raw,{raw} ! {upload} ! comp.sink_0 "
        );
        for (i, l) in self.layers.iter().enumerate() {
            let pad = i + 1;
            // Every layer arrives in system memory (NV12 or BGRA).
            d += &format!(
                "appsrc name=layer{i} is-live=true format=time do-timestamp=true max-buffers=2 leaky-type=downstream block=false \
                 ! queue max-size-buffers=2 leaky=downstream ! "
            );
            let [cl, ct, cr, cb] = l.crop;
            if l.crop != [0; 4] {
                d += &format!("videocrop left={cl} top={ct} right={cr} bottom={cb} ! ");
            }
            if let Some((w, h)) = l.upload_bound() {
                // Shrink to the layer's size before the upload: every upload runs on the one
                // GL thread all layers share, and a 1280×720 camera shown at 427×240 (or a
                // 1080p alert page shown in a corner) cost the full BENCH scene two thirds of
                // its frame rate. Smaller sources pass through untouched.
                d += &format!("videoscale ! video/x-raw,width=[1,{w}],height=[1,{h}] ! ");
            }
            match l.direction() {
                // Rotated on the GPU after the upload; on the CPU before it.
                Some(dir) if self.caps.gl => {
                    d += &format!("{upload} ! glvideoflip video-direction={dir} ! ")
                }
                Some(dir) => d += &format!("videoflip video-direction={dir} ! {upload} ! "),
                None => d += &format!("{upload} ! "),
            }
            if !self.caps.gl {
                // Shaders and masks need the GL compositor; the software path shows the layer plain.
                d += &format!("comp.sink_{pad} ");
                continue;
            }
            if l.color.is_some() {
                d += &format!("glshader name=color{i} ! ");
            }
            match &l.mask {
                Some(mask) if l.width > 0 && l.height > 0 => {
                    // Draw the mask, then the video with "keep where the mask is": the result is
                    // the video, shaped and with the mask's alpha. The mask is scaled to the layer
                    // and uploaded once; imagefreeze then repeats the texture, not the image.
                    d += &format!(
                        "mask{i}.sink_1 \
                         glvideomixer name=mask{i} background=transparent sink_0::zorder=0 sink_1::zorder=1 \
                         sink_0::width={w} sink_0::height={h} sink_1::width={w} sink_1::height={h} \
                         sink_1::blend-function-src-rgb=dst-alpha sink_1::blend-function-dst-rgb=zero \
                         sink_1::blend-function-src-alpha=zero sink_1::blend-function-dst-alpha=one \
                         ! video/x-raw(memory:GLMemory),width={w},height={h},framerate={fps}/1 ! comp.sink_{pad} \
                         filesrc location=\"{path}\" ! decodebin3 ! videoconvert ! videoscale ! video/x-raw,width={w},height={h} ! glupload ! glcolorconvert \
                         ! imagefreeze is-live=true ! video/x-raw(memory:GLMemory),framerate={fps}/1 ! mask{i}.sink_0 ",
                        w = l.width,
                        h = l.height,
                        path = mask.display()
                    );
                }
                _ => d += &format!("comp.sink_{pad} "),
            }
        }
        d
    }

    /// Sets each colour shader's source and uniforms on a freshly parsed pipeline.
    fn setup(&self) -> crate::pipeline::Setup {
        let shaders: Vec<(String, ColorAdjust)> = self
            .layers
            .iter()
            .enumerate()
            .filter_map(|(i, l)| l.color.map(|c| (format!("color{i}"), c)))
            .collect();
        Box::new(move |pipeline: &gst::Pipeline| {
            for (name, c) in &shaders {
                let Some(shader) = pipeline.by_name(name) else {
                    continue;
                };
                shader.set_property("fragment", COLOR_SHADER);
                let uniforms = gst::Structure::builder("uniforms")
                    .field("mul_r", c.multiply[0])
                    .field("mul_g", c.multiply[1])
                    .field("mul_b", c.multiply[2])
                    .field("brightness", c.brightness)
                    .field("contrast", c.contrast)
                    .field("saturation", c.saturation)
                    .build();
                shader.set_property("uniforms", uniforms);
            }
            Ok(())
        })
    }
}

/// Per-layer state the pusher keeps between canvas frames.
#[derive(Default)]
struct LayerFeed {
    /// The caps the source last sent (the appsrc gets them re-stamped to the canvas rate).
    source_caps: Option<gst::Caps>,
    shm: Option<FrameReader>,
    shm_seq: u64,
    shm_buffer: Option<gst::Buffer>,
    shm_fresh: bool,
    /// The source buffer last sent, to tell a new frame from a repeat.
    last_source: Option<gst::Buffer>,
    last_push: Option<Instant>,
}

/// The pusher re-sends every layer once per canvas frame, so each buffer lasts one canvas frame
/// — whatever rate the source runs at. A 15 fps source's caps say each frame lasts 66 ms; pushed
/// every 16.7 ms, those frames overlap and the mixer waits out its timeout instead of producing
/// output (the program fell to ~30 fps with real cameras).
fn at_canvas_rate(caps: &gst::Caps, fps: u32) -> gst::Caps {
    let mut c = caps.copy();
    if let Some(s) = c.make_mut().structure_mut(0) {
        s.set("framerate", gst::Fraction::new(fps as i32, 1));
    }
    c
}

/// Send one frame. Returns the source's size when its caps changed (the first frame
/// included), so a `contain` layer can be re-fitted.
fn push(
    src: &gst_app::AppSrc,
    feed: &mut LayerFeed,
    buffer: &gst::Buffer,
    caps: &gst::Caps,
    fps: u32,
) -> Option<(u32, u32)> {
    let mut resized = None;
    if feed.source_caps.as_ref() != Some(caps) {
        src.set_caps(Some(&at_canvas_rate(caps, fps)));
        feed.source_caps = Some(caps.clone());
        resized = caps.structure(0).and_then(|s| {
            Some((
                s.get::<i32>("width").ok()? as u32,
                s.get::<i32>("height").ok()? as u32,
            ))
        });
    }
    let mut b = buffer.copy(); // shallow: shares memory, own timestamps
    {
        let b = b.make_mut();
        b.set_pts(gst::ClockTime::NONE);
        b.set_dts(gst::ClockTime::NONE);
        // No duration: the mixer keeps showing this frame until a newer one replaces it.
        b.set_duration(gst::ClockTime::NONE);
    }
    let _ = src.push_buffer(b);
    feed.last_push = Some(Instant::now());
    resized
}

/// Re-fit a `contain` layer's pad to its source's new size.
fn refit(pad: Option<&gst::Pad>, layer: &Placement, size: Option<(u32, u32)>) {
    if let (Some(pad), Some((w, h))) = (pad, size)
        && let Some((x, y, fw, fh)) = layer.fitted(w, h)
    {
        pad.set_property("xpos", x);
        pad.set_property("ypos", y);
        pad.set_property("width", fw);
        pad.set_property("height", fh);
    }
}

/// Re-send a layer's frame at least this often even when the source hasn't changed it, in
/// case the mixer let it go.
const KEEPALIVE: Duration = Duration::from_secs(1);

/// Whether a layer should be (re)sent now: a new source frame, or the keepalive is due.
fn due(feed: &LayerFeed, fresh: bool) -> bool {
    fresh || feed.last_push.is_none_or(|t| t.elapsed() >= KEEPALIVE)
}

fn run_pusher(
    stop: Arc<AtomicBool>,
    srcs: Vec<(gst_app::AppSrc, Placement)>,
    pads: Vec<Option<gst::Pad>>,
    control: Arc<ProgramControl>,
    frames: Arc<FrameRegistry>,
    fps: u32,
) {
    let tick = Duration::from_secs_f64(1.0 / f64::from(fps.max(1)));
    let mut feeds: BTreeMap<usize, LayerFeed> = BTreeMap::new();
    let mut applied: Vec<Option<(f64, u32)>> = vec![None; srcs.len()];
    let mut next = Instant::now();
    let debug = std::env::var_os("CW_DEBUG_PUSHER").is_some();
    let (mut ticks, mut worst, mut window) = (0u32, Duration::ZERO, Instant::now());
    while !stop.load(Ordering::Relaxed) {
        // Scene state first: alpha and z-order on the mixer's pads, only when they change.
        let state = control.pad_state(Instant::now());
        for (i, s) in state.iter().enumerate() {
            if applied[i] != Some(*s)
                && let Some(Some(pad)) = pads.get(i)
            {
                pad.set_property("alpha", s.0);
                pad.set_property("zorder", s.1);
                applied[i] = Some(*s);
            }
        }
        for (i, (src, layer)) in srcs.iter().enumerate() {
            if state.get(i).is_some_and(|(alpha, _)| *alpha <= 0.0) {
                continue; // not on program: don't spend a copy and an upload on it
            }
            let feed = feeds.entry(i).or_default();
            match frames.get(&layer.source) {
                Some(FrameSource::Mailbox(mb)) => {
                    let sample = mb.lock().unwrap().clone();
                    if let Some(s) = sample
                        && let (Some(buf), Some(caps)) = (s.buffer_owned(), s.caps_owned())
                    {
                        // Only a new frame (or the keepalive) is sent: re-sending the same
                        // frame every canvas tick re-uploaded it to the GPU each time and held
                        // the program well under 60 fps with real cameras.
                        let fresh = feed
                            .last_source
                            .as_ref()
                            .is_none_or(|b| b.as_ptr() != buf.as_ptr());
                        if due(feed, fresh) {
                            let size = push(src, feed, &buf, &caps, fps);
                            refit(pads.get(i).and_then(Option::as_ref), layer, size);
                            feed.last_source = Some(buf);
                        }
                    }
                }
                Some(FrameSource::Shm(path)) => {
                    if feed.shm.is_none() {
                        feed.shm = FrameReader::open(&path).ok();
                        feed.shm_seq = 0;
                    }
                    if let Some(r) = &feed.shm {
                        let seq = r.seq();
                        if seq != feed.shm_seq && seq > 0 {
                            let mut pixels = Vec::new();
                            if r.read(&mut pixels).is_some() {
                                feed.shm_buffer = Some(gst::Buffer::from_mut_slice(pixels));
                                feed.shm_seq = seq;
                                feed.shm_fresh = true;
                            }
                        }
                        if r.heartbeat_age_ms() > 2000 {
                            feed.shm = None; // helper gone or restarted: reopen next time
                            feed.shm_buffer = None;
                        }
                        let fresh = std::mem::take(&mut feed.shm_fresh);
                        if let (Some(buf), Some(r)) = (feed.shm_buffer.clone(), &feed.shm)
                            && due(feed, fresh)
                        {
                            let caps = gst::Caps::builder("video/x-raw")
                                .field("format", "BGRA")
                                .field("width", r.width as i32)
                                .field("height", r.height as i32)
                                .field("framerate", gst::Fraction::new(fps as i32, 1))
                                .build();
                            let size = push(src, feed, &buf, &caps, fps);
                            refit(pads.get(i).and_then(Option::as_ref), layer, size);
                        }
                    }
                }
                None => {}
            }
        }
        if debug {
            let took = Instant::now().duration_since(next);
            ticks += 1;
            worst = worst.max(took);
            if window.elapsed() >= Duration::from_secs(3) {
                eprintln!(
                    "pusher: {:.1} ticks/s, slowest tick {:?}",
                    f64::from(ticks) / window.elapsed().as_secs_f64(),
                    worst
                );
                (ticks, worst, window) = (0, Duration::ZERO, Instant::now());
            }
        }
        next += tick;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else {
            next = now; // running behind: don't try to catch up with a burst
        }
    }
}

impl Unit for CompositorUnit {
    fn start(&mut self) -> Result<(), String> {
        let mut inner = PipelineUnit::new(self.description(), Duration::from_secs(2))
            .with_mailbox(self.program.clone())
            .with_setup(self.setup());
        inner.start()?;
        let srcs = (0..self.layers.len())
            .map(|i| {
                inner
                    .element(&format!("layer{i}"))
                    .and_then(|e| e.downcast::<gst_app::AppSrc>().ok())
                    .map(|s| (s, self.layers[i].clone()))
                    .ok_or_else(|| format!("compositor has no appsrc for layer {i}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let comp = inner.element("comp").ok_or("compositor has no mixer")?;
        let pads = (0..self.layers.len())
            .map(|i| comp.static_pad(&format!("sink_{}", i + 1)))
            .collect::<Vec<_>>();
        let stop = Arc::new(AtomicBool::new(false));
        let (frames, fps, flag, control) = (
            self.frames.clone(),
            self.canvas.fps,
            stop.clone(),
            self.control.clone(),
        );
        let thread = std::thread::Builder::new()
            .name("cw-compositor".into())
            .spawn(move || run_pusher(flag, srcs, pads, control, frames, fps))
            .map_err(|e| format!("pusher thread: {e}"))?;
        self.pusher = Some((stop, thread));
        self.inner = Some(inner);
        Ok(())
    }

    fn stop(&mut self) {
        if let Some((stop, thread)) = self.pusher.take() {
            stop.store(true, Ordering::Relaxed);
            let _ = thread.join();
        }
        if let Some(mut inner) = self.inner.take() {
            inner.stop();
        }
    }

    fn health(&mut self) -> UnitHealth {
        match &mut self.inner {
            Some(inner) => inner.health(),
            None => UnitHealth::Failed("not running".into()),
        }
    }
}

impl Drop for CompositorUnit {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoder_sizes_are_scaled_on_the_gpu_before_download() {
        let d = unit(true, vec![])
            .encode_sizes([(1280, 720), (1920, 1080), (1280, 720)])
            .description();
        assert_eq!(
            d.matches("channel=cw-program-video-1280x720").count(),
            1,
            "{d}"
        );
        assert!(
            !d.contains("cw-program-video-1920x1080"),
            "canvas size needs no copy: {d}"
        );
        assert!(
            d.contains("glcolorscale ! video/x-raw(memory:GLMemory),width=1280,height=720,framerate=60/1 ! glcolorconvert ! gldownload ! video/x-raw,format=NV12 ! intervideosink sync=false channel=cw-program-video-1280x720"),
            "{d}"
        );
        let sw = unit(false, vec![])
            .encode_sizes([(1280, 720)])
            .description();
        assert!(
            sw.contains("videoscale ! video/x-raw,width=1280,height=720"),
            "{sw}"
        );
    }

    fn unit(gl: bool, layers: Vec<Placement>) -> CompositorUnit {
        CompositorUnit::new(
            Canvas {
                width: 1920,
                height: 1080,
                fps: 60,
            },
            layers,
            Default::default(),
            MediaCaps {
                va: true,
                gl,
                dmabuf: false,
            },
        )
    }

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
        }
    }

    #[test]
    fn rotation_flips_on_the_gpu_or_the_cpu() {
        let mut mevo = layer("mevo", 0, 0, 1920, 1080, 1.0, false);
        mevo.rotation = 180;
        let gl = unit(true, vec![mevo.clone()]).description();
        assert!(
            gl.contains(
                "glupload ! glcolorconvert ! glvideoflip video-direction=180 ! comp.sink_1"
            ),
            "{gl}"
        );
        let sw = unit(false, vec![mevo]).description();
        assert!(
            sw.contains("videoflip video-direction=180 ! videoconvert ! comp.sink_1"),
            "{sw}"
        );
    }

    #[test]
    fn layers_shrink_to_their_box_before_the_upload() {
        let pip = layer("pixy", 12, 10, 427, 240, 1.0, false);
        let natural = layer("logo", 40, 40, 0, 0, 1.0, true);
        let mut fitted = layer("window", 0, 0, 1050, 895, 1.0, true);
        fitted.contain = Some((0.0, 0.0));
        let mut turned = layer("mevo", 0, 0, 1920, 1080, 1.0, false);
        turned.rotation = 180;
        let d = unit(true, vec![pip, natural, fitted, turned]).description();
        assert!(
            d.contains("appsrc name=layer0 ")
                && d.contains("videoscale ! video/x-raw,width=[1,428],height=[1,240] ! glupload"),
            "a picture-in-picture is shrunk on the CPU, to even sides: {d}"
        );
        assert_eq!(
            d.matches("videoscale ! video/x-raw,width=[").count(),
            1,
            "natural-size, contain and rotated layers are sized at run time: {d}"
        );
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

    #[test]
    fn crop_color_and_mask_build_their_branches() {
        let mut pixy = layer("pixy", 12, 10, 427, 240, 1.0, false);
        pixy.mask = Some("/srv/mask-rounded.png".into());
        let mut bg = layer("mevo", 0, 0, 1920, 1080, 1.0, false);
        bg.color = Some(ColorAdjust {
            multiply: [0.6; 3],
            brightness: 0.0,
            contrast: 1.0,
            saturation: 1.0,
        });
        let mut alerts = layer("alerts", 0, 0, 0, 0, 1.0, true);
        alerts.crop = [0, 0, 1187, 463];
        let d = unit(true, vec![bg, pixy, alerts]).description();
        assert!(
            d.contains("glupload ! glcolorconvert ! glshader name=color0 ! comp.sink_1"),
            "{d}"
        );
        assert!(
            d.contains("glupload ! glcolorconvert ! mask1.sink_1 glvideomixer name=mask1 background=transparent"),
            "{d}"
        );
        assert!(
            d.contains("sink_1::blend-function-src-rgb=dst-alpha"),
            "{d}"
        );
        assert!(
            d.contains("filesrc location=\"/srv/mask-rounded.png\" ! decodebin3 ! videoconvert ! videoscale ! video/x-raw,width=427,height=240 ! glupload ! glcolorconvert ! imagefreeze"),
            "the mask is scaled and uploaded once, then repeated on the GPU: {d}"
        );
        assert!(
            d.contains("width=427,height=240,framerate=60/1 ! comp.sink_2"),
            "{d}"
        );
        assert!(
            d.contains("videocrop left=0 top=0 right=1187 bottom=463 ! glupload"),
            "{d}"
        );
    }

    #[test]
    fn description_places_each_layer_above_the_background() {
        let d = unit(
            true,
            vec![
                layer("mevo", 0, 0, 1920, 1080, 1.0, false),
                layer("pixy", 1380, 640, 480, 270, 1.0, false),
                layer("logo", 40, 40, 0, 0, 0.8, true),
            ],
        )
        .description();
        assert!(
            d.starts_with(
                "glvideomixer name=comp background=black latency=40000000 sink_0::zorder=0 "
            ),
            "{d}"
        );
        assert!(
            d.contains("sink_2::xpos=1380 sink_2::ypos=640 sink_2::alpha=1 sink_2::zorder=1001 sink_2::width=480"),
            "{d}"
        );
        assert!(
            d.contains("sink_3::alpha=0.8") && !d.contains("sink_3::width"),
            "natural size: {d}"
        );
        assert!(
            d.contains("video/x-raw(memory:GLMemory),width=1920,height=1080,framerate=60/1"),
            "{d}"
        );
        assert!(
            d.contains("gldownload ! video/x-raw,format=NV12 ! identity name=cw-tap"),
            "program leaves as NV12 for the encoders: {d}"
        );
        assert!(
            d.contains("videotestsrc is-live=true pattern=black") && d.contains("comp.sink_0"),
            "{d}"
        );
        for i in 0..3 {
            assert!(d.contains(&format!("appsrc name=layer{i} ")), "{d}");
        }
        assert!(
            !d.contains("vacompositor"),
            "VA compositing drops per-pixel alpha on radeonsi: {d}"
        );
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
        assert!(
            ctl.replace_plan(PadPlan::new(&edited)).is_err(),
            "GL-style controls refuse"
        );
        ctl.allow_replan();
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

    #[test]
    fn description_starts_with_the_starting_scene_visible() {
        let u = CompositorUnit::with_scenes(
            Canvas {
                width: 1920,
                height: 1080,
                fps: 60,
            },
            &bench_scenes(),
            "overhead",
            Default::default(),
            MediaCaps {
                va: true,
                gl: true,
                dmabuf: false,
            },
        )
        .unwrap();
        let d = u.description();
        assert!(
            d.contains("sink_1::xpos=0 sink_1::ypos=0 sink_1::alpha=0 "),
            "benchhud starts hidden: {d}"
        );
        assert!(
            d.contains("sink_3::xpos=0 sink_3::ypos=0 sink_3::alpha=1 "),
            "mevo starts shown: {d}"
        );
    }

    #[test]
    fn software_fallback_and_preview() {
        let d = unit(false, vec![]).preview_png("/tmp/p.png").description();
        assert!(
            d.starts_with("compositor name=comp") && !d.contains("GLMemory"),
            "{d}"
        );
        assert!(
            d.contains("pngenc ! multifilesink location=\"/tmp/p.png\""),
            "{d}"
        );
    }
}
