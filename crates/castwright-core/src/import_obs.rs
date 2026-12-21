// SPDX-License-Identifier: AGPL-3.0-or-later
//! Import an OBS Studio scene collection (`basic/scenes/<name>.json`) as a Castwright config.
//!
//! The import keeps what Castwright can show the same way — cameras, SRT feeds, media,
//! images, browser pages, window captures, nested scenes, crops, rotations, bounds, masks and
//! colour filters — and reports everything else as a note instead of guessing. Notes name
//! sources, never their settings: browser-source URLs often carry tokens.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::config::Config;
use crate::model::{
    Anchor, AudioPolicy, Canvas, Codec, Crop, Filter, Fit, Id, Scene, SceneItem, Source,
    SourceKind, Transform, V4l2Format,
};

/// Finds a source's picture size when the collection doesn't record it.
pub trait Probe {
    /// Width and height of the frames `kind` produces, if it can be found.
    fn video_size(&self, kind: &SourceKind) -> Option<(u32, u32)>;

    /// A name for `device` (`/dev/videoN`) that survives a replug, like its
    /// `/dev/v4l/by-id/` link.
    fn stable_device(&self, _device: &str) -> Option<String> {
        None
    }
}

/// A probe that only reads files: PNG headers for images.
pub struct FileProbe;

impl Probe for FileProbe {
    fn video_size(&self, kind: &SourceKind) -> Option<(u32, u32)> {
        match kind {
            SourceKind::Image { path } => png_size(path),
            _ => None,
        }
    }
}

/// A PNG's width and height from its IHDR chunk.
pub fn png_size(path: &Path) -> Option<(u32, u32)> {
    use std::io::Read;
    let mut head = [0u8; 24];
    std::fs::File::open(path).ok()?.read_exact(&mut head).ok()?;
    if &head[..8] != b"\x89PNG\r\n\x1a\n" || &head[12..16] != b"IHDR" {
        return None;
    }
    let be = |b: &[u8]| u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
    Some((be(&head[16..20]), be(&head[20..24])))
}

/// The imported config and what didn't carry over.
#[derive(Debug)]
pub struct ObsImport {
    pub config: Config,
    pub notes: Vec<String>,
}

/// The canvas from an OBS profile's `basic.ini`: base resolution and frame rate.
pub fn canvas_from_basic_ini(ini: &str) -> Option<Canvas> {
    let mut video = BTreeMap::new();
    let mut section = "";
    for line in ini.lines() {
        let line = line.trim();
        if let Some(s) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section = s;
        } else if section == "Video"
            && let Some((k, v)) = line.split_once('=')
        {
            video.insert(k.trim(), v.trim());
        }
    }
    let num = |k: &str| video.get(k).and_then(|v| v.parse::<f64>().ok());
    let fps = match video.get("FPSType").copied().unwrap_or("0") {
        "1" => num("FPSInt")?,
        "2" => num("FPSNum")? / num("FPSDen")?.max(1.0),
        _ => num("FPSCommon")?,
    };
    Some(Canvas {
        width: num("BaseCX")? as u32,
        height: num("BaseCY")? as u32,
        fps: fps.round().max(1.0) as u32,
        ..Canvas::default()
    })
}

/// Import `collection` onto `canvas`.
pub fn import(collection: &Value, canvas: Canvas, probe: &dyn Probe) -> ObsImport {
    let mut im = Importer {
        canvas,
        probe,
        notes: Vec::new(),
        sources: Vec::new(),
        source_ids: BTreeMap::new(),
        scene_ids: BTreeMap::new(),
        sizes: BTreeMap::new(),
        source_filters: BTreeMap::new(),
        source_alpha: BTreeMap::new(),
        no_size: BTreeSet::new(),
    };
    let empty = Vec::new();
    let all = collection["sources"].as_array().unwrap_or(&empty);

    // Scene ids first: items refer to scenes by name, and scenes may nest ones defined later.
    let order = scene_order(collection, all);
    let mut taken = BTreeSet::new();
    for name in &order {
        im.scene_ids.insert(name.clone(), unique(&mut taken, name));
    }
    let mut taken = BTreeSet::new();
    for s in all.iter().filter(|s| s["id"] != "scene") {
        im.source(s, &mut taken);
    }

    let mut scenes = Vec::new();
    for name in &order {
        let Some(s) = all
            .iter()
            .find(|s| s["id"] == "scene" && s["name"] == **name)
        else {
            continue;
        };
        scenes.push(im.scene(s));
    }
    for name in std::mem::take(&mut im.no_size) {
        im.note(format!(
            "`{name}`: no known picture size; placed as if it were the canvas size"
        ));
    }
    // A scene's own filters apply wherever the scene shows: give them to each of its items.
    for s in all.iter().filter(|s| s["id"] == "scene") {
        let name = s["name"].as_str().unwrap_or_default();
        let filters = im.filters(name, &s["filters"]);
        if filters.is_empty() {
            continue;
        }
        if let Some(scene) = scenes.iter_mut().find(|sc| sc.name == name) {
            for item in &mut scene.items {
                item.filters.extend(filters.iter().cloned());
            }
            if scene.items.len() > 1 {
                im.note(format!(
                    "scene `{name}`: its filters are applied to each of its items, not to the scene as a whole"
                ));
            }
        }
    }

    if collection["groups"]
        .as_array()
        .is_some_and(|g| !g.is_empty())
    {
        im.note("groups aren't imported yet: their items are left out".into());
    }
    for key in [
        "DesktopAudioDevice1",
        "DesktopAudioDevice2",
        "AuxAudioDevice1",
        "AuxAudioDevice2",
        "AuxAudioDevice3",
    ] {
        if collection[key].is_object() {
            im.note(format!(
                "global audio device `{key}` isn't imported: add a pipewire-audio source for it if the show needs it"
            ));
        }
    }

    let mut config = Config::new();
    config.canvas = im.canvas.clone();
    config.program_scene = collection["current_program_scene"]
        .as_str()
        .and_then(|n| im.scene_ids.get(n))
        .cloned();
    config.sources = std::mem::take(&mut im.sources);
    config.scenes = scenes;
    ObsImport {
        config,
        notes: im.notes,
    }
}

/// Scene names in the order OBS lists them, then any scene the order misses.
fn scene_order(collection: &Value, all: &[Value]) -> Vec<String> {
    let mut order: Vec<String> = collection["scene_order"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s["name"].as_str().map(String::from))
        .collect();
    for s in all.iter().filter(|s| s["id"] == "scene") {
        if let Some(n) = s["name"].as_str()
            && !order.iter().any(|o| o == n)
        {
            order.push(n.into());
        }
    }
    order
}

/// A lower-case, dash-separated id from `name`, unique within `taken`.
fn unique(taken: &mut BTreeSet<String>, name: &str) -> Id {
    let mut slug = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }
    let slug = slug.trim_end_matches('-');
    let base = if slug.is_empty() { "item" } else { slug };
    let mut id = base.to_string();
    let mut n = 2;
    while !taken.insert(id.clone()) {
        id = format!("{base}-{n}");
        n += 1;
    }
    Id::new(id)
}

struct Importer<'a> {
    canvas: Canvas,
    probe: &'a dyn Probe,
    notes: Vec<String>,
    sources: Vec<Source>,
    /// OBS source name → Castwright id, for the sources that imported.
    source_ids: BTreeMap<String, Id>,
    scene_ids: BTreeMap<String, Id>,
    /// Picture size per imported source id.
    sizes: BTreeMap<Id, (u32, u32)>,
    /// Filters each source's items get.
    source_filters: BTreeMap<Id, Vec<Filter>>,
    /// Opacity a browser page's CSS gives the whole source.
    source_alpha: BTreeMap<Id, f32>,
    /// Sources placed without a known size, by OBS name.
    no_size: BTreeSet<String>,
}

impl Importer<'_> {
    fn note(&mut self, n: String) {
        if !self.notes.contains(&n) {
            self.notes.push(n);
        }
    }

    fn source(&mut self, s: &Value, taken: &mut BTreeSet<String>) {
        let name = s["name"].as_str().unwrap_or("unnamed").to_string();
        let kind_id = s["id"].as_str().unwrap_or_default();
        let st = &s["settings"];
        let muted = s["muted"].as_bool().unwrap_or(false);
        let mut audio = if muted {
            AudioPolicy::Drop
        } else {
            AudioPolicy::Use
        };
        let mut size: Option<(u32, u32)> = None;
        let mut css_alpha = None;
        let kind = match kind_id {
            "v4l2_input" => {
                let mut device = st["device_id"].as_str().unwrap_or_default().to_string();
                // `/dev/videoN` can change number when the camera is replugged.
                if let Some(stable) = self.probe.stable_device(&device) {
                    self.note(format!(
                        "`{name}`: {device} imported as {stable}, which survives a replug"
                    ));
                    device = stable;
                }
                // Resolution packs width into the high 32 bits: (w << 32) | h.
                let (width, height) = match st["resolution"].as_u64() {
                    Some(r) if r > 0 => (Some((r >> 32) as u32), Some(r as u32)),
                    _ => (None, None),
                };
                let format = match st["pixelformat"].as_u64() {
                    Some(f) if f == fourcc(b"MJPG") => Some(V4l2Format::Mjpeg),
                    Some(_) => Some(V4l2Format::Raw),
                    None => None,
                };
                if let (Some(w), Some(h)) = (width, height) {
                    size = Some((w, h));
                }
                let fps = st["framerate"]
                    .as_u64()
                    .filter(|f| *f > 0)
                    .and_then(|f| {
                        u32::try_from(f >> 32)
                            .ok()
                            .zip(u32::try_from(f & 0xFFFF_FFFF).ok())
                    })
                    .filter(|(num, den)| *den > 0 && *num > 0)
                    .map(|(num, den)| num.div_ceil(den));
                SourceKind::V4l2 {
                    device,
                    format,
                    width,
                    height,
                    fps,
                    controls: Default::default(),
                }
            }
            "ffmpeg_source" => {
                if st["is_local_file"].as_bool().unwrap_or(false) {
                    SourceKind::Media {
                        path: PathBuf::from(st["local_file"].as_str().unwrap_or_default()),
                        looping: st["looping"].as_bool().unwrap_or(false),
                    }
                } else {
                    let input = st["input"].as_str().unwrap_or_default();
                    if input.starts_with("udp://") || input.starts_with("srt://") {
                        // ffmpeg's query options (timeout, overrun_nonfatal) mean nothing to
                        // udpsrc; SRT keeps its own (streamid, passphrase…).
                        let uri = if input.starts_with("udp://") {
                            input.split('?').next().unwrap_or(input)
                        } else {
                            input
                        };
                        self.note(format!(
                            "`{name}`: network stream imported as an srt source, assumed HEVC MPEG-TS; set `codec = \"h264\"` if it isn't"
                        ));
                        SourceKind::Srt {
                            uri: uri.into(),
                            codec: Codec::Hevc,
                            latency_ms: 300,
                            stall_timeout_s: crate::model::DEFAULT_STALL_TIMEOUT_S,
                            camera: None,
                            controls: Default::default(),
                        }
                    } else {
                        self.note(format!(
                            "`{name}`: network media source of a kind Castwright can't open yet; left out"
                        ));
                        return;
                    }
                }
            }
            "image_source" => SourceKind::Image {
                path: PathBuf::from(st["file"].as_str().unwrap_or_default()),
            },
            "color_source" | "color_source_v2" | "color_source_v3" => {
                let w = st["width"].as_u64().unwrap_or(u64::from(self.canvas.width)) as u32;
                let h = st["height"]
                    .as_u64()
                    .unwrap_or(u64::from(self.canvas.height)) as u32;
                size = Some((w, h));
                let abgr = st["color"].as_u64().unwrap_or(0xFFFF_FFFF) as u32;
                SourceKind::Color {
                    color: abgr_hex(abgr, true),
                }
            }
            "browser_source" => {
                let local = st["is_local_file"].as_bool().unwrap_or(false);
                let url = if local {
                    format!("file://{}", st["local_file"].as_str().unwrap_or_default())
                } else {
                    st["url"].as_str().unwrap_or_default().to_string()
                };
                let width = st["width"].as_u64().unwrap_or(800) as u32;
                let height = st["height"].as_u64().unwrap_or(600) as u32;
                size = Some((width, height));
                // A browser page's sound reaches OBS's mixer only when rerouted.
                if !st["reroute_audio"].as_bool().unwrap_or(false) {
                    audio = AudioPolicy::Drop;
                }
                if let Some(css) = st["css"].as_str().filter(|c| !c.trim().is_empty()) {
                    self.note(format!(
                        "`{name}`: OBS's custom CSS isn't injected; the page shows as it is served"
                    ));
                    css_alpha = css_opacity(css);
                }
                let fps = if st["fps_custom"].as_bool().unwrap_or(false) {
                    st["fps"].as_u64().unwrap_or(30) as u32
                } else {
                    30
                };
                SourceKind::Browser {
                    url,
                    width,
                    height,
                    fps,
                    paint: Default::default(),
                    // OBS's "Refresh browser when scene becomes active".
                    reload_when_active: st["restart_when_active"].as_bool().unwrap_or(false),
                }
            }
            "pulse_input_capture" | "pulse_output_capture" => {
                let node = st["device_id"].as_str().unwrap_or("default");
                let output = kind_id == "pulse_output_capture";
                let node = match (node, output) {
                    // Desktop audio from the default output: follow it, as OBS does.
                    ("default", true) => "@DEFAULT_MONITOR@".to_string(),
                    ("default", false) => {
                        self.note(format!(
                            "`{name}`: OBS used the default device; name the PipeWire node in `node`"
                        ));
                        node.to_string()
                    }
                    // OBS names an output by its sink; the engine captures `<sink>.monitor`.
                    (n, true) if !n.ends_with(".monitor") => format!("{n}.monitor"),
                    (n, _) => n.to_string(),
                };
                SourceKind::PipewireAudio { node }
            }
            "pipewire-screen-capture-source" | "pipewire-window-capture-source" => {
                self.note(format!(
                    "`{name}`: window capture — pick the window once when the engine first starts it"
                ));
                let hint = name
                    .trim_end_matches(" Window")
                    .trim_end_matches(" Capture")
                    .to_string();
                SourceKind::WindowCapture {
                    title_hint: Some(hint),
                }
            }
            other => {
                self.note(format!(
                    "`{name}`: OBS source kind `{other}` isn't supported; left out"
                ));
                return;
            }
        };
        let heard = audio == AudioPolicy::Use
            && matches!(
                kind,
                SourceKind::PipewireAudio { .. }
                    | SourceKind::Media { .. }
                    | SourceKind::Srt { .. }
                    | SourceKind::Browser { .. }
            );
        // OBS's fader, linear like the mixer's. Only sources whose audio is heard keep it.
        let volume = s["volume"]
            .as_f64()
            .filter(|v| heard && v.is_finite() && *v >= 0.0)
            .unwrap_or(1.0);
        let id = unique(taken, &name);
        if size.is_none() {
            size = self.probe.video_size(&kind);
        }
        if let Some(sz) = size {
            self.sizes.insert(id.clone(), sz);
        }
        let filters = self.filters(&name, &s["filters"]);
        if !filters.is_empty() {
            self.source_filters.insert(id.clone(), filters);
        }
        if let Some(a) = css_alpha {
            self.source_alpha.insert(id.clone(), a);
        }
        self.source_ids.insert(name.clone(), id.clone());
        self.sources.push(Source {
            fallback: None,
            id,
            name,
            kind,
            audio,
            volume,
            mute: false,
            offset_ms: 0,
            video_delay_ms: 0,
            profiles: Vec::new(),
            extra: toml::Table::new(),
        });
    }

    fn filters(&mut self, owner: &str, filters: &Value) -> Vec<Filter> {
        let mut out = Vec::new();
        for f in filters.as_array().into_iter().flatten() {
            if f["enabled"].as_bool() == Some(false) {
                continue;
            }
            let st = &f["settings"];
            let fname = f["name"].as_str().unwrap_or_default();
            let id = f["id"].as_str().unwrap_or_default();
            match id {
                "mask_filter" | "mask_filter_v2" => {
                    let kind = st["type"].as_str().unwrap_or("mask_color_filter.effect");
                    if !kind.starts_with("mask_alpha") {
                        self.note(format!(
                            "`{owner}`: mask filter `{fname}` is a colour mask; imported as an alpha mask"
                        ));
                    }
                }
                "color_filter" | "color_filter_v2"
                    if st["color_add"]
                        .as_u64()
                        .is_some_and(|c| c & 0x00FF_FFFF != 0) =>
                {
                    self.note(format!(
                        "`{owner}`: colour filter `{fname}` adds a colour; that part isn't imported"
                    ));
                }
                "chroma_key_filter" | "chroma_key_filter_v2" => {
                    let tweaked = ["opacity", "contrast", "brightness", "gamma"]
                        .iter()
                        .any(|k| {
                            st[*k]
                                .as_f64()
                                .is_some_and(|v| v != if *k == "opacity" { 1.0 } else { 0.0 })
                        });
                    if tweaked {
                        self.note(format!(
                            "`{owner}`: chroma key `{fname}` also adjusts colour; that part isn't imported"
                        ));
                    }
                }
                _ => {}
            }
            match filter_from_obs(id, st) {
                Some(filter) => out.push(filter),
                None => self.note(format!(
                    "`{owner}`: filter `{fname}` ({id}) isn't supported; left off"
                )),
            }
        }
        out
    }

    fn scene(&mut self, s: &Value) -> Scene {
        let name = s["name"].as_str().unwrap_or_default().to_string();
        let id = self.scene_ids[&name].clone();
        let mut items = Vec::new();
        for it in s["settings"]["items"].as_array().into_iter().flatten() {
            let target = it["name"].as_str().unwrap_or_default();
            if let Some(item) = self.item(&name, target, it) {
                items.push(item);
            }
        }
        Scene {
            id,
            name,
            items,
            profiles: Vec::new(),
            transition: None,
            switch: Vec::new(),
            extra: toml::Table::new(),
        }
    }

    fn item(&mut self, scene: &str, target: &str, it: &Value) -> Option<SceneItem> {
        let visible = it["visible"].as_bool().unwrap_or(true);
        let crop = Crop {
            left: it["crop_left"].as_u64().unwrap_or(0) as u32,
            top: it["crop_top"].as_u64().unwrap_or(0) as u32,
            right: it["crop_right"].as_u64().unwrap_or(0) as u32,
            bottom: it["crop_bottom"].as_u64().unwrap_or(0) as u32,
        };
        let locked = it["locked"].as_bool().unwrap_or(false);
        let raw_rot = it["rot"].as_f64().unwrap_or(0.0);
        let rotation = (((raw_rot / 90.0).round() as i64).rem_euclid(4) * 90) as u16;
        if (raw_rot - (raw_rot / 90.0).round() * 90.0).abs() > 0.5 {
            self.note(format!(
                "scene `{scene}`: `{target}` is rotated {raw_rot:.1}°; rounded to {rotation}°"
            ));
        }

        if let Some(nested) = self.scene_ids.get(target).cloned() {
            let identity = crop == Crop::default()
                && rotation == 0
                && xy(&it["pos"]) == (0.0, 0.0)
                && xy(&it["scale"]) == (1.0, 1.0)
                && it["bounds_type"].as_u64().unwrap_or(0) == 0;
            if !identity {
                self.note(format!(
                    "scene `{scene}`: nested scene `{target}` is moved or scaled; nested scenes show full-canvas for now"
                ));
            }
            return Some(SceneItem {
                fallback: None,
                source: None,
                scene: Some(nested),
                transform: None,
                crop: Crop::default(),
                rotation: 0,
                alpha: 1.0,
                visible,
                filters: Vec::new(),
                filters_off: Vec::new(),
                locked,
                name: None,
                extra: toml::Table::new(),
            });
        }

        let Some(id) = self.source_ids.get(target).cloned() else {
            self.note(format!(
                "scene `{scene}`: item `{target}` was left out (its source didn't import)"
            ));
            return None;
        };
        let source = self.sources.iter().find(|s| s.id == id)?;
        let has_video = source.kind.has_video();
        let filters = self.source_filters.get(&id).cloned().unwrap_or_default();
        let alpha = self.source_alpha.get(&id).copied().unwrap_or(1.0);
        if !has_video {
            // Audio-only: kept in the scene, which decides when it's heard (as in OBS).
            return Some(SceneItem {
                fallback: None,
                source: Some(id),
                scene: None,
                transform: None,
                crop: Crop::default(),
                rotation: 0,
                alpha: 1.0,
                visible,
                filters: Vec::new(),
                filters_off: Vec::new(),
                locked,
                name: None,
                extra: toml::Table::new(),
            });
        }

        let size = self.sizes.get(&id).copied();
        let bounds_type = it["bounds_type"].as_u64().unwrap_or(0);
        let (transform, crop) = if bounds_type == 0 {
            let (w, h) = match size {
                Some(s) => s,
                None => {
                    self.no_size.insert(target.to_string());
                    (self.canvas.width, self.canvas.height)
                }
            };
            let cw = w.saturating_sub(crop.left + crop.right) as f64;
            let ch = h.saturating_sub(crop.top + crop.bottom) as f64;
            let (sx, sy) = xy(&it["scale"]);
            let (x, y, bw, bh) = placed(
                xy(&it["pos"]),
                cw * sx,
                ch * sy,
                align(&it["align"]),
                raw_rot,
            );
            (
                Transform {
                    x: x as f32,
                    y: y as f32,
                    width: bw as f32,
                    height: bh as f32,
                    fit: Fit::Stretch,
                    anchor: Anchor::Center,
                },
                crop,
            )
        } else {
            let (bw, bh) = xy(&it["bounds"]);
            let (x, y, w, h) = placed(xy(&it["pos"]), bw, bh, align(&it["align"]), raw_rot);
            let fit = match bounds_type {
                1 => Fit::Stretch,
                2 => Fit::Contain,
                _ => {
                    self.note(format!(
                        "scene `{scene}`: `{target}` uses an OBS bounding-box mode Castwright doesn't have; it's fitted inside the box instead"
                    ));
                    Fit::Contain
                }
            };
            let (ax, ay) = align(&it["bounds_align"]);
            (
                Transform {
                    x: x as f32,
                    y: y as f32,
                    width: w as f32,
                    height: h as f32,
                    fit,
                    anchor: anchor_of(ax, ay),
                },
                crop,
            )
        };
        Some(SceneItem {
            fallback: None,
            source: Some(id),
            scene: None,
            transform: Some(transform),
            crop,
            rotation,
            alpha,
            visible,
            filters,
            filters_off: Vec::new(),
            locked,
            name: None,
            extra: toml::Table::new(),
        })
    }
}

fn fourcc(c: &[u8; 4]) -> u64 {
    u64::from(u32::from_le_bytes(*c))
}

/// OBS colours are 0xAABBGGRR. `#rrggbb`, or `#rrggbbaa` with `alpha` when not opaque.
/// An OBS filter (`id` and `settings`, as in a scene collection or obs-websocket) as a
/// Castwright filter. `None`: a kind Castwright doesn't draw.
pub fn filter_from_obs(id: &str, st: &Value) -> Option<Filter> {
    Some(match id {
        "mask_filter" | "mask_filter_v2" => Filter::ImageMask {
            path: PathBuf::from(st["image_path"].as_str().unwrap_or_default()),
        },
        "color_filter" | "color_filter_v2" => {
            let multiply = st["color_multiply"]
                .as_u64()
                .map(|c| c as u32)
                .filter(|c| c & 0x00FF_FFFF != 0x00FF_FFFF)
                .map(|c| abgr_hex(c, false));
            let f32_of = |k: &str| st[k].as_f64().unwrap_or(0.0) as f32;
            // v1 stores opacity as a percentage; v2 as 0–1.
            let opacity = match (id, st["opacity"].as_f64()) {
                (_, None) => 1.0,
                ("color_filter", Some(o)) => (o / 100.0) as f32,
                (_, Some(o)) => o as f32,
            };
            Filter::Color {
                multiply,
                brightness: f32_of("brightness"),
                contrast: 1.0 + f32_of("contrast"),
                saturation: 1.0 + f32_of("saturation"),
                hue: f32_of("hue_shift"),
                opacity,
            }
        }
        "chroma_key_filter" | "chroma_key_filter_v2" => {
            // OBS stores these as 1–1000.
            let per_mille = |k: &str, d: f64| (st[k].as_f64().unwrap_or(d) / 1000.0) as f32;
            let color = match st["key_color_type"].as_str().unwrap_or("green") {
                "blue" => "#0000ff".to_string(),
                "magenta" => "#ff00ff".to_string(),
                "custom" => abgr_hex(st["key_color"].as_u64().unwrap_or(0x00FF00) as u32, false),
                _ => "#00ff00".to_string(),
            };
            Filter::ChromaKey {
                color,
                similarity: per_mille("similarity", 400.0),
                smoothness: per_mille("smoothness", 80.0),
                spill: per_mille("spill", 100.0),
            }
        }
        "sharpness_filter" | "sharpness_filter_v2" => Filter::Sharpen {
            amount: st["sharpness"].as_f64().unwrap_or(0.08) as f32,
        },
        "clut_filter" => Filter::Lut {
            path: PathBuf::from(st["image_path"].as_str().unwrap_or_default()),
            amount: st["clut_amount"].as_f64().unwrap_or(1.0) as f32,
        },
        _ => return None,
    })
}

/// A Castwright filter as OBS has it: the filter kind and its settings.
pub fn filter_to_obs(f: &Filter) -> (&'static str, Value) {
    let abgr = |hex: &str| {
        crate::model::parse_color(hex).map(|argb| {
            let (r, g, b) = ((argb >> 16) & 0xFF, (argb >> 8) & 0xFF, argb & 0xFF);
            0xFF00_0000u32 | (b << 16) | (g << 8) | r
        })
    };
    let n = |v: f32| f64::from(v);
    match f {
        Filter::ImageMask { path } => (
            "mask_filter_v2",
            serde_json::json!({ "type": "mask_alpha_filter.effect", "image_path": path }),
        ),
        Filter::Color {
            multiply,
            brightness,
            contrast,
            saturation,
            hue,
            opacity,
        } => (
            "color_filter_v2",
            serde_json::json!({
                "color_multiply": multiply.as_deref().and_then(abgr).unwrap_or(0xFFFF_FFFF),
                "brightness": n(*brightness),
                "contrast": n(*contrast) - 1.0,
                "saturation": n(*saturation) - 1.0,
                "hue_shift": n(*hue),
                "opacity": n(*opacity),
            }),
        ),
        Filter::ChromaKey {
            color,
            similarity,
            smoothness,
            spill,
        } => (
            "chroma_key_filter_v2",
            serde_json::json!({
                "key_color_type": "custom",
                "key_color": abgr(color).unwrap_or(0xFF00_FF00),
                "similarity": (n(*similarity) * 1000.0).round(),
                "smoothness": (n(*smoothness) * 1000.0).round(),
                "spill": (n(*spill) * 1000.0).round(),
            }),
        ),
        Filter::Sharpen { amount } => (
            "sharpness_filter_v2",
            serde_json::json!({ "sharpness": n(*amount) }),
        ),
        Filter::Lut { path, amount } => (
            "clut_filter",
            serde_json::json!({ "image_path": path, "clut_amount": n(*amount) }),
        ),
    }
}

/// What OBS would call a filter of this kind.
pub fn filter_label(f: &Filter) -> &'static str {
    match f {
        Filter::ImageMask { .. } => "Image Mask",
        Filter::Color { .. } => "Color Correction",
        Filter::ChromaKey { .. } => "Chroma Key",
        Filter::Sharpen { .. } => "Sharpen",
        Filter::Lut { .. } => "Apply LUT",
    }
}

/// Where plugins serve by default, for [`map_plugin_urls`]: chatwright's overlay and dock
/// (duplexchat's, before its rename) were at `http://127.0.0.1:3131` under OBS.
pub const PLUGIN_ORIGINS: &[(&str, &str)] = &[
    ("chatwright", "http://127.0.0.1:3131"),
    ("chatwright", "http://localhost:3131"),
];

/// The origins [`map_plugin_urls`] maps for these installed plugins: each one's defaults
/// from [`PLUGIN_ORIGINS`], and the `base_url` it runs on now, if it's running. A plugin
/// installed under an id it has since been renamed from maps to its new id
/// ([`crate::plugins::RENAMED`]): duplexchat 1.x installed gives `plugin://chatwright/…`.
pub fn plugin_origins<'a>(
    installed: impl IntoIterator<Item = (&'a str, Option<&'a str>)>,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (id, base_url) in installed {
        let id = crate::plugins::canonical_plugin_id(id);
        for (plugin, origin) in PLUGIN_ORIGINS {
            if *plugin == id {
                out.push((id.to_string(), origin.to_string()));
            }
        }
        if let Some(b) = base_url {
            out.push((id.to_string(), b.trim_end_matches('/').to_string()));
        }
    }
    out
}

/// Points browser sources at installed plugins instead of their ports (#239): a source at
/// `<origin>/<rest>` for some `(plugin, origin)` in `origins` becomes
/// `plugin://<plugin>/<rest>`, so it follows the plugin wherever it runs. The caller passes
/// only installed plugins (from [`PLUGIN_ORIGINS`] and running plugins' `base_url`s); this is
/// opt-in (`--plugin-urls`, `plugin_urls: true`). Returns a note per source changed, naming
/// the source and plugin, never the URL.
pub fn map_plugin_urls(config: &mut Config, origins: &[(String, String)]) -> Vec<String> {
    let mut notes = Vec::new();
    for source in &mut config.sources {
        let SourceKind::Browser { url, .. } = &mut source.kind else {
            continue;
        };
        let found = origins.iter().find_map(|(plugin, origin)| {
            let origin = origin.trim_end_matches('/');
            let head = url.get(..origin.len())?;
            let rest = &url[origin.len()..];
            (head.eq_ignore_ascii_case(origin)
                && (rest.is_empty() || rest.starts_with(['/', '?', '#'])))
            .then(|| (plugin.clone(), rest.to_string()))
        });
        if let Some((plugin, rest)) = found {
            *url = format!(
                "{}{plugin}{}{rest}",
                crate::plugin_url::SCHEME,
                if rest.starts_with('/') { "" } else { "/" }
            );
            notes.push(format!(
                "`{}`: now loads from the {plugin} plugin (`plugin://{plugin}/…`), so it follows {plugin}'s port",
                source.name
            ));
        }
    }
    notes
}

fn abgr_hex(c: u32, alpha: bool) -> String {
    let (r, g, b, a) = (c & 0xFF, (c >> 8) & 0xFF, (c >> 16) & 0xFF, c >> 24);
    if alpha && a != 0xFF {
        format!("#{r:02x}{g:02x}{b:02x}{a:02x}")
    } else {
        format!("#{r:02x}{g:02x}{b:02x}")
    }
}

fn xy(v: &Value) -> (f64, f64) {
    (
        v["x"].as_f64().unwrap_or(0.0),
        v["y"].as_f64().unwrap_or(0.0),
    )
}

/// OBS alignment flags as fractions of a box: left 1, right 2, top 4, bottom 8; 0 is centre.
fn align(v: &Value) -> (f64, f64) {
    let a = v.as_u64().unwrap_or(5);
    let x = if a & 1 != 0 {
        0.0
    } else if a & 2 != 0 {
        1.0
    } else {
        0.5
    };
    let y = if a & 4 != 0 {
        0.0
    } else if a & 8 != 0 {
        1.0
    } else {
        0.5
    };
    (x, y)
}

fn anchor_of(x: f64, y: f64) -> Anchor {
    use Anchor::*;
    match ((x * 2.0) as u8, (y * 2.0) as u8) {
        (0, 0) => TopLeft,
        (1, 0) => Top,
        (2, 0) => TopRight,
        (0, 1) => Left,
        (2, 1) => Right,
        (0, 2) => BottomLeft,
        (1, 2) => Bottom,
        (2, 2) => BottomRight,
        _ => Center,
    }
}

/// The canvas box of a `w`×`h` item whose `align` point sits at `pos`, rotated `rot` degrees
/// clockwise about that point: x, y, width, height of the rotated item's bounding box.
fn placed(pos: (f64, f64), w: f64, h: f64, align: (f64, f64), rot: f64) -> (f64, f64, f64, f64) {
    let (ox, oy) = (w * align.0, h * align.1);
    let (sin, cos) = rot.to_radians().sin_cos();
    let corners = [(0.0, 0.0), (w, 0.0), (0.0, h), (w, h)].map(|(cx, cy)| {
        let (dx, dy) = (cx - ox, cy - oy);
        (pos.0 + dx * cos - dy * sin, pos.1 + dx * sin + dy * cos)
    });
    let fold = |f: fn(f64, f64) -> f64, init: f64, pick: fn(&(f64, f64)) -> f64| {
        corners.iter().map(pick).fold(init, f)
    };
    let (x0, x1) = (
        fold(f64::min, f64::INFINITY, |c| c.0),
        fold(f64::max, f64::NEG_INFINITY, |c| c.0),
    );
    let (y0, y1) = (
        fold(f64::min, f64::INFINITY, |c| c.1),
        fold(f64::max, f64::NEG_INFINITY, |c| c.1),
    );
    let r = |v: f64| (v * 1000.0).round() / 1000.0;
    (r(x0), r(y0), r(x1 - x0), r(y1 - y0))
}

/// An `opacity:` declaration in custom CSS, e.g. `body { opacity: 0.8 }`.
fn css_opacity(css: &str) -> Option<f32> {
    let at = css.find("opacity")?;
    let rest = css[at + "opacity".len()..].trim_start().strip_prefix(':')?;
    let num: String = rest
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    num.parse::<f32>().ok().filter(|a| (0.0..1.0).contains(a))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_about_the_alignment_point() {
        // OBS's upside-down Mevo: top-left aligned at the far corner, turned 180°.
        assert_eq!(
            placed((1920.0, 1080.0), 1920.0, 1080.0, (0.0, 0.0), 180.0),
            (0.0, 0.0, 1920.0, 1080.0)
        );
        // A quarter turn about the centre swaps the sides around the same centre.
        assert_eq!(
            placed((960.0, 540.0), 400.0, 200.0, (0.5, 0.5), 90.0),
            (860.0, 340.0, 200.0, 400.0)
        );
    }

    #[test]
    fn ids_are_slugs_and_unique() {
        let mut t = BTreeSet::new();
        assert_eq!(unique(&mut t, "Scope Camera").as_str(), "scope-camera");
        assert_eq!(unique(&mut t, "Scope  Camera!").as_str(), "scope-camera-2");
        assert_eq!(unique(&mut t, "✨").as_str(), "item");
    }

    #[test]
    fn obs_colours_and_css() {
        assert_eq!(abgr_hex(4288256409, false), "#999999");
        assert_eq!(abgr_hex(0x80FF_0000, true), "#0000ff80");
        assert_eq!(css_opacity("body { opacity: 0.8; }"), Some(0.8));
        assert_eq!(css_opacity("body { margin: 0 }"), None);
    }

    #[test]
    fn profile_frame_rate_follows_its_type() {
        let ini = "[General]\nName=x\n[Video]\nBaseCX=1920\nBaseCY=1080\nFPSType=2\nFPSCommon=60\nFPSInt=30\nFPSNum=30000\nFPSDen=1001\n";
        assert_eq!(
            canvas_from_basic_ini(ini),
            Some(Canvas {
                width: 1920,
                height: 1080,
                fps: 30,
                ..Canvas::default()
            })
        );
        let common = ini.replace("FPSType=2", "FPSType=0");
        assert_eq!(canvas_from_basic_ini(&common).unwrap().fps, 60);
    }

    #[test]
    fn maps_plugin_ports_to_plugin_urls() {
        let browser = |id: &str, url: &str| -> crate::model::Source {
            serde_json::from_value(serde_json::json!({
                "id": id, "name": id.to_uppercase(), "kind": "browser",
                "url": url, "width": 450, "height": 700, "fps": 30,
            }))
            .unwrap()
        };
        let mut config = Config {
            sources: vec![
                browser("chat", "http://127.0.0.1:3131/overlay?size=22"),
                browser("dock", "http://localhost:3131"),
                browser("other", "http://127.0.0.1:31310/overlay"),
                browser("alerts", "https://example.com/alerts"),
            ],
            ..Config::default()
        };
        let origins: Vec<(String, String)> = PLUGIN_ORIGINS
            .iter()
            .map(|(p, o)| (p.to_string(), o.to_string()))
            .collect();
        let notes = map_plugin_urls(&mut config, &origins);
        let urls: Vec<_> = config
            .sources
            .iter()
            .map(|s| match &s.kind {
                SourceKind::Browser { url, .. } => url.as_str(),
                _ => "",
            })
            .collect();
        assert_eq!(
            urls,
            [
                "plugin://chatwright/overlay?size=22",
                "plugin://chatwright/",
                "http://127.0.0.1:31310/overlay",
                "https://example.com/alerts",
            ]
        );
        assert_eq!(notes.len(), 2);
        assert!(notes[0].starts_with("`CHAT`"), "{}", notes[0]);
        assert!(!notes[0].contains("3131"), "notes never carry the URL");
        // Not installed: nothing to map.
        let mut config2 = Config {
            sources: vec![browser("chat", "http://127.0.0.1:3131/overlay")],
            ..Config::default()
        };
        assert!(map_plugin_urls(&mut config2, &[]).is_empty());
    }
}
