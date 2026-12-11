// SPDX-License-Identifier: AGPL-3.0-or-later
//! A still of any scene, on program or not (castwright/castwright#284): thumbnails for the
//! desk's scene list and its OBS import dialog.
//!
//! The program compositor renders only what's on program, so a still of another scene is drawn
//! once, small, apart from it: a [`StillRenderer`] has a wgpu device of its own and draws on its
//! own thread, so the program's render loop never waits for it and never draws a frame less.
//! Stills are drawn one at a time.
//!
//! Sources are read, never started: a source that's running gives its latest frame (the one
//! the compositor would take next, from its mailbox or shared-memory file), so a still opens no
//! camera and costs the source nothing. One that isn't running, or is offline, shows its layer's
//! fallback (a slate, a colour or another source) as the program would, or nothing. Each
//! source's [`Shown`] says which. Frames that live on the GPU (DMA-BUFs) are never imported
//! here: their layer counts as not running.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Mutex;

use castwright_compositor::{ChromaKey, Compositor, Draw, Gpu, Lut, Pixels, Rect, SourceTexture};
use castwright_core::frame_shm::FrameReader;

use crate::compositor::{FallbackShow, Placement, SceneLayers};
use crate::frames::FrameSource;
use crate::wgpu_compositor::{decode_image, fallback_rect, layer_rect, upload_system};

/// The widest still a renderer draws.
pub const MAX_WIDTH: u32 = 640;

/// What a source showed in a still.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shown {
    /// Its latest frame: it's running.
    Live,
    /// It isn't running, so its layer showed its fallback.
    Placeholder,
    /// It isn't running and has no fallback that could show: nothing was drawn for it.
    Blank,
}

impl Shown {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Placeholder => "placeholder",
            Self::Blank => "blank",
        }
    }
}

/// A scene drawn small: tightly packed RGBA, and what each of its sources showed, in the order
/// the scene's layers first use them.
#[derive(Debug, Clone)]
pub struct Still {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub sources: Vec<(String, Shown)>,
}

/// Where the still reads a source's latest frame, if it's running.
pub trait StillFrames {
    fn get(&self, source: &str) -> Option<FrameSource>;
}

impl StillFrames for crate::frames::FrameRegistry {
    fn get(&self, source: &str) -> Option<FrameSource> {
        crate::frames::FrameRegistry::get(self, source)
    }
}

impl<F: Fn(&str) -> Option<FrameSource>> StillFrames for F {
    fn get(&self, source: &str) -> Option<FrameSource> {
        self(source)
    }
}

/// Draws scene stills one at a time on a GPU device of its own, made on first use and kept.
#[derive(Default)]
pub struct StillRenderer {
    gpu: Mutex<Option<Gpu>>,
}

/// The still's size for a `canvas` drawn `width` wide (at most [`MAX_WIDTH`], and never wider
/// than the canvas): even sides, the canvas's aspect ratio.
pub fn still_size(canvas: (u32, u32), width: u32) -> (u32, u32) {
    let (cw, ch) = (canvas.0.max(2), canvas.1.max(2));
    let w = width.clamp(16, MAX_WIDTH).min(cw) & !1;
    let h = ((u64::from(w) * u64::from(ch) + u64::from(cw) / 2) / u64::from(cw)) as u32;
    (w.max(2), (h.max(2) + 1) & !1)
}

impl StillRenderer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Draw `scene` (its layers bottom first, hidden items left out) as it would look on a
    /// `canvas`-size program, `width` wide. `offline`: sources the engine has as down, which show
    /// their fallbacks even if a stale frame is still about. Blocks while it draws; a second
    /// caller waits for the first.
    pub fn render(
        &self,
        canvas: (u32, u32),
        scene: &SceneLayers,
        width: u32,
        frames: &dyn StillFrames,
        offline: &BTreeSet<String>,
    ) -> Result<Still, String> {
        let mut gpu = self.gpu.lock().unwrap_or_else(|e| e.into_inner());
        if gpu.is_none() {
            *gpu = Some(Gpu::new().map_err(|e| e.to_string())?);
        }
        let gpu = gpu.as_ref().expect("just made");
        render_on(gpu, canvas, scene, width, frames, offline)
    }
}

/// [`StillRenderer::render`] on a given GPU.
pub fn render_on(
    gpu: &Gpu,
    canvas: (u32, u32),
    scene: &SceneLayers,
    width: u32,
    frames: &dyn StillFrames,
    offline: &BTreeSet<String>,
) -> Result<Still, String> {
    let (w, h) = still_size(canvas, width);
    let scale = w as f32 / canvas.0.max(1) as f32;
    let mut comp = Compositor::new(gpu, w, h).map_err(|e| e.to_string())?;
    let layers: Vec<&Placement> = scene
        .layers
        .iter()
        .enumerate()
        .filter(|(i, _)| {
            let item = scene.items.get(*i).copied().unwrap_or(*i);
            !scene.hidden.contains(&item)
        })
        .map(|(_, p)| p)
        .collect();

    // Every source a layer or a fallback could show, uploaded once if it's running.
    let mut live: BTreeMap<String, Option<SourceTexture>> = BTreeMap::new();
    let mut wanted: Vec<&str> = Vec::new();
    for p in &layers {
        wanted.push(&p.source);
        for s in p.fallback.iter().flat_map(|f| &f.chain) {
            if let FallbackShow::Source(id) = s {
                wanted.push(id);
            }
        }
    }
    for id in wanted {
        if live.contains_key(id) {
            continue;
        }
        let tex = if offline.contains(id) {
            None
        } else {
            frames.get(id).and_then(|src| upload(&comp, src))
        };
        live.insert(id.to_string(), tex);
    }

    let mut slates: BTreeMap<PathBuf, Option<SourceTexture>> = BTreeMap::new();
    let mut solids: BTreeMap<[u8; 4], SourceTexture> = BTreeMap::new();
    let mut masks: BTreeMap<(PathBuf, i32, i32), Option<SourceTexture>> = BTreeMap::new();
    let mut luts: BTreeMap<PathBuf, Option<Lut>> = BTreeMap::new();
    let mut sources: Vec<(String, Shown)> = Vec::new();
    // What each layer draws: (layer, picture, its place on the canvas, is it the source's own).
    let mut picks: Vec<(&Placement, Pick, Rect, bool)> = Vec::new();
    for p in &layers {
        let own = live.get(&p.source).and_then(Option::as_ref);
        let shown;
        if let Some(t) = own {
            shown = Shown::Live;
            if let Some(rect) = layer_rect(p, t.width(), t.height()) {
                picks.push((p, Pick::Source(p.source.clone()), rect, true));
            }
        } else {
            // The first fallback that can show, as the program picks it.
            let mut found = None;
            for s in p.fallback.iter().flat_map(|f| &f.chain) {
                match s {
                    FallbackShow::Image(path) => {
                        let tex = slates
                            .entry(path.clone())
                            .or_insert_with(|| slate(&comp, path));
                        if let Some(t) = tex {
                            found =
                                Some((Pick::Slate(path.clone()), Some((t.width(), t.height()))));
                            break;
                        }
                    }
                    FallbackShow::Color(c) => {
                        if !solids.contains_key(c) {
                            let mut t = None;
                            let px: Vec<u8> = c.iter().copied().cycle().take(16).collect();
                            comp.upload(
                                &mut t,
                                2,
                                2,
                                Pixels::Rgba {
                                    data: &px,
                                    stride: 8,
                                },
                            )
                            .map_err(|e| e.to_string())?;
                            if let Some(t) = t {
                                solids.insert(*c, t);
                            }
                        }
                        found = Some((Pick::Solid(*c), None));
                        break;
                    }
                    FallbackShow::Source(id) => {
                        if let Some(t) = live.get(id).and_then(Option::as_ref) {
                            found = Some((Pick::Source(id.clone()), Some((t.width(), t.height()))));
                            break;
                        }
                    }
                }
            }
            match found {
                Some((pick, size)) => {
                    shown = Shown::Placeholder;
                    if let Some(rect) = fallback_rect(p, None, size) {
                        picks.push((p, pick, rect, false));
                    }
                }
                None => shown = Shown::Blank,
            }
        }
        if !sources.iter().any(|(id, _)| id == &p.source) {
            sources.push((p.source.clone(), shown));
        }
        if let Some(path) = &p.mask
            && p.width > 0
            && p.height > 0
        {
            let (mw, mh) = (
                ((p.width as f32 * scale).round() as i32).max(1),
                ((p.height as f32 * scale).round() as i32).max(1),
            );
            masks.entry((path.clone(), mw, mh)).or_insert_with(|| {
                decode_image(path, Some((mw, mh)))
                    .ok()
                    .and_then(|(w, h, data)| texture(&comp, w, h, &data))
            });
        }
        if let Some((path, _)) = &p.effects.lut {
            luts.entry(path.clone()).or_insert_with(|| {
                crate::lut::load(path)
                    .ok()
                    .and_then(|(n, data)| comp.lut(n, &data).ok())
            });
        }
    }

    let draws: Vec<Draw<'_>> = picks
        .iter()
        .filter_map(|(p, pick, rect, own)| {
            let source = match pick {
                Pick::Source(id) => live.get(id)?.as_ref()?,
                Pick::Slate(path) => slates.get(path)?.as_ref()?,
                Pick::Solid(c) => solids.get(c)?,
            };
            let rect = Rect {
                x: rect.x * scale,
                y: rect.y * scale,
                width: rect.width * scale,
                height: rect.height * scale,
            };
            let mask = p.mask.as_ref().and_then(|path| {
                let mw = ((p.width as f32 * scale).round() as i32).max(1);
                let mh = ((p.height as f32 * scale).round() as i32).max(1);
                masks.get(&(path.clone(), mw, mh))?.as_ref()
            });
            if !own {
                // A placeholder: none of the camera's crop, rotation or effects.
                return Some(Draw {
                    alpha: p.alpha as f32,
                    mask,
                    ..Draw::new(source, rect)
                });
            }
            Some(Draw {
                source,
                rect,
                crop: p.crop,
                rotation: p.rotation,
                alpha: p.alpha as f32,
                color: p.color.map_or(castwright_compositor::Color::NEUTRAL, |c| {
                    castwright_compositor::Color {
                        multiply: c.multiply,
                        brightness: c.brightness,
                        contrast: c.contrast,
                        saturation: c.saturation,
                    }
                }),
                mask,
                sharpen: p.effects.sharpen,
                key: p.effects.key.map(|k| ChromaKey {
                    color: k.color,
                    similarity: k.similarity,
                    smoothness: k.smoothness,
                    spill: k.spill,
                }),
                lut: p
                    .effects
                    .lut
                    .as_ref()
                    .and_then(|(path, a)| Some((luts.get(path)?.as_ref()?, *a))),
            })
        })
        .collect();
    comp.render(&draws).map_err(|e| e.to_string())?;
    drop(draws);
    let rgba = comp.read_canvas().map_err(|e| e.to_string())?;
    Ok(Still {
        width: w,
        height: h,
        rgba,
        sources,
    })
}

/// What a layer draws in a still.
enum Pick {
    Source(String),
    Slate(PathBuf),
    Solid([u8; 4]),
}

fn texture(comp: &Compositor, w: u32, h: u32, rgba: &[u8]) -> Option<SourceTexture> {
    let mut t = None;
    comp.upload(
        &mut t,
        w,
        h,
        Pixels::Rgba {
            data: rgba,
            stride: w * 4,
        },
    )
    .ok()?;
    t
}

fn slate(comp: &Compositor, path: &std::path::Path) -> Option<SourceTexture> {
    let (w, h, data) = decode_image(path, None).ok()?;
    texture(comp, w, h, &data)
}

/// A running source's latest frame on this still's GPU, if it has one in system memory.
fn upload(comp: &Compositor, src: FrameSource) -> Option<SourceTexture> {
    match src {
        FrameSource::Mailbox(mb) => {
            let sample = mb.lock().unwrap_or_else(|e| e.into_inner()).clone()?;
            let (buf, caps) = (sample.buffer_owned()?, sample.caps_owned()?);
            // Frames on the GPU (DMA-BUF, VA) stay there: importing them is the program's
            // business alone (castwright/castwright#186).
            if caps
                .features(0)
                .is_some_and(|f| !f.is_any() && f.iter().any(|f| f != "memory:SystemMemory"))
            {
                return None;
            }
            let mut t = None;
            upload_system(comp, &mut t, &buf, &caps).ok()?;
            t
        }
        FrameSource::Shm(path) => upload_shm(comp, &path),
        // A GPU-painted view: its frame read back from the program's GPU (this still renders
        // on a GPU of its own), or its frame file while its helper paints on the CPU.
        #[cfg(unix)]
        FrameSource::BrowserGpu { shm, feed } => match feed.still() {
            Some((w, h, pixels)) => {
                let mut t = None;
                comp.upload(
                    &mut t,
                    w,
                    h,
                    Pixels::Bgra {
                        data: &pixels,
                        stride: w * 4,
                    },
                )
                .ok()?;
                t
            }
            None => upload_shm(comp, &shm),
        },
    }
}

fn upload_shm(comp: &Compositor, path: &std::path::Path) -> Option<SourceTexture> {
    let r = FrameReader::open(path).ok()?;
    if r.seq() == 0 || r.heartbeat_age_ms() > 2000 {
        return None; // nothing drawn yet, or the browser host is gone
    }
    let mut pixels = Vec::new();
    if !(0..3).any(|_| r.read(&mut pixels).is_some()) {
        return None;
    }
    let mut t = None;
    comp.upload(
        &mut t,
        r.width,
        r.height,
        Pixels::Bgra {
            data: &pixels,
            stride: r.width * 4,
        },
    )
    .ok()?;
    t
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compositor::LayerFallback;
    use crate::frames::Mailbox;
    use gstreamer as gst;
    use std::sync::Arc;
    use std::time::Duration;

    /// The GPU, if there is one (lavapipe will do); CI sets `CW_REQUIRE_GPU` so it can't skip.
    fn gpu() -> Option<Gpu> {
        match Gpu::new() {
            Ok(g) => Some(g),
            Err(e) if std::env::var_os("CW_REQUIRE_GPU").is_some() => panic!("{e}"),
            Err(e) => {
                eprintln!("skipping: {e}");
                None
            }
        }
    }

    fn layer(source: &str, x: i32, y: i32, w: i32, h: i32) -> Placement {
        Placement {
            source: source.into(),
            x,
            y,
            width: w,
            height: h,
            alpha: 1.0,
            transparent: false,
            crop: [0; 4],
            mask: None,
            color: None,
            effects: Default::default(),
            rotation: 0,
            contain: None,
            fallback: None,
        }
    }

    /// A mailbox holding one solid RGBA frame, as a running source's would.
    fn solid_mailbox(px: [u8; 4], w: u32, h: u32) -> Mailbox {
        gst::init().unwrap();
        let data: Vec<u8> = px
            .iter()
            .copied()
            .cycle()
            .take((w * h * 4) as usize)
            .collect();
        let caps = gst::Caps::builder("video/x-raw")
            .field("format", "RGBA")
            .field("width", w as i32)
            .field("height", h as i32)
            .field("framerate", gst::Fraction::new(30, 1))
            .build();
        let sample = gst::Sample::builder()
            .buffer(&gst::Buffer::from_mut_slice(data))
            .caps(&caps)
            .build();
        Arc::new(Mutex::new(Some(sample)))
    }

    fn px(s: &Still, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * s.width + x) * 4) as usize;
        s.rgba[i..i + 4].try_into().unwrap()
    }

    fn shown(s: &Still, id: &str) -> Option<Shown> {
        s.sources.iter().find(|(i, _)| i == id).map(|(_, s)| *s)
    }

    #[test]
    fn still_sizes_keep_the_canvas_shape_and_are_capped() {
        assert_eq!(still_size((1920, 1080), 320), (320, 180));
        assert_eq!(still_size((1920, 1080), 99_999), (640, 360));
        assert_eq!(still_size((1920, 1080), 1), (16, 10));
        assert_eq!(still_size((1080, 1920), 321), (320, 570));
        // Never wider than the canvas itself.
        assert_eq!(still_size((200, 100), 640), (200, 100));
    }

    #[test]
    fn a_scene_off_program_draws_running_sources_scaled() {
        let Some(gpu) = gpu() else { return };
        let red = solid_mailbox([200, 0, 0, 255], 64, 36);
        // The left half of a 1920×1080 canvas; a second layer of a source that isn't running.
        let scene = SceneLayers::new(
            "other",
            vec![
                layer("cam", 0, 0, 960, 1080),
                layer("gone", 960, 0, 960, 1080),
            ],
        );
        let frames = |id: &str| (id == "cam").then(|| FrameSource::Mailbox(red.clone()));
        let s = render_on(&gpu, (1920, 1080), &scene, 320, &frames, &BTreeSet::new()).unwrap();
        assert_eq!((s.width, s.height, s.rgba.len()), (320, 180, 320 * 180 * 4));
        assert_eq!(px(&s, 40, 90), [200, 0, 0, 255]);
        assert_eq!(px(&s, 280, 90), [0, 0, 0, 255], "nothing drawn for `gone`");
        assert_eq!(
            s.sources,
            [("cam".into(), Shown::Live), ("gone".into(), Shown::Blank)]
        );
    }

    #[test]
    fn a_source_not_running_shows_its_fallback_and_says_so() {
        let Some(gpu) = gpu() else { return };
        let blue = solid_mailbox([0, 0, 200, 255], 16, 16);
        let mut cam = layer("cam", 0, 0, 960, 1080);
        cam.fallback = Some(LayerFallback {
            chain: vec![
                FallbackShow::Image("/no/such/slate.png".into()),
                FallbackShow::Color([0, 200, 0, 255]),
            ],
            grace: Duration::from_secs(2),
            fade: Duration::ZERO,
        });
        let mut cam2 = layer("cam2", 960, 0, 960, 1080);
        cam2.fallback = Some(LayerFallback {
            chain: vec![FallbackShow::Source("backup".into())],
            grace: Duration::ZERO,
            fade: Duration::ZERO,
        });
        let scene = SceneLayers::new("s", vec![cam, cam2]);
        // cam2 has a stale frame but is offline: its backup stands in.
        let stale = solid_mailbox([255, 255, 255, 255], 16, 16);
        let frames = |id: &str| match id {
            "backup" => Some(FrameSource::Mailbox(blue.clone())),
            "cam2" => Some(FrameSource::Mailbox(stale.clone())),
            _ => None,
        };
        let offline: BTreeSet<String> = ["cam2".to_string()].into();
        let s = render_on(&gpu, (1920, 1080), &scene, 320, &frames, &offline).unwrap();
        assert_eq!(
            px(&s, 40, 90),
            [0, 200, 0, 255],
            "the colour, past a broken slate"
        );
        assert_eq!(px(&s, 280, 90), [0, 0, 200, 255], "the backup source");
        assert_eq!(shown(&s, "cam"), Some(Shown::Placeholder));
        assert_eq!(shown(&s, "cam2"), Some(Shown::Placeholder));
    }

    #[test]
    fn hidden_items_and_gpu_frames_are_left_out() {
        let Some(gpu) = gpu() else { return };
        let red = solid_mailbox([200, 0, 0, 255], 16, 16);
        // A frame whose caps say it lives in a DMA-BUF: never imported here.
        let dmabuf: Mailbox = {
            let mb = solid_mailbox([0, 0, 200, 255], 16, 16);
            let sample = mb.lock().unwrap().clone().unwrap();
            let mut caps = sample.caps_owned().unwrap();
            caps.make_mut()
                .set_features(0, Some(gst::CapsFeatures::new(["memory:DMABuf"])));
            let s = gst::Sample::builder()
                .buffer(&sample.buffer_owned().unwrap())
                .caps(&caps)
                .build();
            Arc::new(Mutex::new(Some(s)))
        };
        let mut scene = SceneLayers::new(
            "s",
            vec![
                layer("cam", 0, 0, 960, 1080),
                layer("va", 960, 0, 960, 1080),
            ],
        );
        let frames = |id: &str| match id {
            "cam" => Some(FrameSource::Mailbox(red.clone())),
            "va" => Some(FrameSource::Mailbox(dmabuf.clone())),
            _ => None,
        };
        let s = render_on(&gpu, (1920, 1080), &scene, 64, &frames, &BTreeSet::new()).unwrap();
        assert_eq!(px(&s, 8, 18), [200, 0, 0, 255]);
        assert_eq!(px(&s, 56, 18), [0, 0, 0, 255]);
        assert_eq!(shown(&s, "va"), Some(Shown::Blank));
        scene.hidden = vec![0];
        let s = render_on(&gpu, (1920, 1080), &scene, 64, &frames, &BTreeSet::new()).unwrap();
        assert_eq!(px(&s, 8, 18), [0, 0, 0, 255], "hidden item");
        assert_eq!(shown(&s, "cam"), None);
    }

    #[test]
    fn a_renderer_serializes_and_encodes() {
        let red = solid_mailbox([200, 0, 0, 255], 16, 16);
        let r = Arc::new(StillRenderer::new());
        if gpu().is_none() {
            return;
        }
        let scene = Arc::new(SceneLayers::new("s", vec![layer("cam", 0, 0, 1920, 1080)]));
        let threads: Vec<_> = (0..3)
            .map(|_| {
                let (r, scene, red) = (r.clone(), scene.clone(), red.clone());
                std::thread::spawn(move || {
                    let frames = move |_: &str| Some(FrameSource::Mailbox(red.clone()));
                    r.render((1920, 1080), &scene, 160, &frames, &BTreeSet::new())
                        .unwrap()
                })
            })
            .collect();
        for t in threads {
            let s = t.join().unwrap();
            let png = crate::screenshot::encode_rgba(
                s.rgba,
                s.width,
                s.height,
                crate::screenshot::Shot {
                    format: crate::screenshot::ImageFormat::Png,
                    width: None,
                    height: None,
                    quality: None,
                },
            )
            .unwrap();
            assert_eq!(&png[..4], b"\x89PNG");
        }
    }
}
