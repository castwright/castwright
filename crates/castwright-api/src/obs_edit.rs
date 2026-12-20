// SPDX-License-Identifier: AGPL-3.0-or-later
//! obs-websocket's scene and scene-item editing requests, as [`Op`]s on the engine's editor,
//! and `scene.edited` events back as OBS's events.
//!
//! Castwright places an item in a box (`x`, `y`, `width`, `height`, stretched or fitted
//! inside), which is OBS's "bounds". So a transform here is always a bounds transform:
//! `boundsWidth`/`boundsHeight` size it and `scaleX`/`scaleY` stay 1. Scene item ids are
//! positions counted from the bottom, from 1, as everywhere in Castwright's obs-websocket.

use serde_json::{Value, json};

use castwright_core::Config;
use castwright_core::edit::{ItemPatch, Op};
use castwright_core::import_obs::{filter_from_obs, filter_label, filter_to_obs};
use castwright_core::model::{
    Anchor, Filter, Fit, Id, Scene, SceneItem, Source, SourceKind, Transform,
};

use crate::obs::{ObsReply, intent, status};
use crate::{AppState, Edit};

/// OBS's alignment bits.
const LEFT: u64 = 1;
const RIGHT: u64 = 2;
const TOP: u64 = 4;
const BOTTOM: u64 = 8;

fn anchor_bits(a: Anchor) -> u64 {
    use Anchor::*;
    match a {
        TopLeft => TOP | LEFT,
        Top => TOP,
        TopRight => TOP | RIGHT,
        Left => LEFT,
        Center => 0,
        Right => RIGHT,
        BottomLeft => BOTTOM | LEFT,
        Bottom => BOTTOM,
        BottomRight => BOTTOM | RIGHT,
    }
}

fn bits_anchor(b: u64) -> Option<Anchor> {
    use Anchor::*;
    Some(match b {
        5 => TopLeft,
        4 => Top,
        6 => TopRight,
        1 => Left,
        0 => Center,
        2 => Right,
        9 => BottomLeft,
        8 => Bottom,
        10 => BottomRight,
        _ => return None,
    })
}

/// An item's placement as an OBS `sceneItemTransform`.
pub(crate) fn obs_transform(item: &SceneItem) -> Value {
    let (x, y, w, h, bounds, anchor) = match &item.transform {
        Some(t) => (
            t.x,
            t.y,
            t.width,
            t.height,
            match t.fit {
                Fit::Stretch => "OBS_BOUNDS_STRETCH",
                Fit::Contain => "OBS_BOUNDS_SCALE_INNER",
            },
            t.anchor,
        ),
        None => (0.0, 0.0, 0.0, 0.0, "OBS_BOUNDS_NONE", Anchor::Center),
    };
    json!({
        "positionX": x, "positionY": y,
        "alignment": TOP | LEFT,
        "rotation": item.rotation,
        "scaleX": 1.0, "scaleY": 1.0,
        "width": w, "height": h,
        "sourceWidth": 0, "sourceHeight": 0,
        "boundsType": bounds,
        "boundsAlignment": anchor_bits(anchor),
        "boundsWidth": w, "boundsHeight": h,
        "cropLeft": item.crop.left, "cropTop": item.crop.top,
        "cropRight": item.crop.right, "cropBottom": item.crop.bottom,
        "cropToBounds": false,
    })
}

type Bad = (u16, String);

fn str_req<'a>(data: &'a Value, field: &str) -> Result<&'a str, Bad> {
    data.get(field).and_then(Value::as_str).ok_or((
        status::MISSING_REQUEST_FIELD,
        format!("Your request is missing the `{field}` field."),
    ))
}

fn no_filter(name: &str) -> Bad {
    (
        status::RESOURCE_NOT_FOUND,
        format!("No filter `{name}` on that source."),
    )
}

fn bad(field: &str, why: &str) -> Bad {
    (status::INVALID_REQUEST_FIELD, format!("`{field}`: {why}"))
}

fn num(t: &Value, field: &str) -> Result<Option<f64>, Bad> {
    match t.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_f64().map(Some).ok_or((
            status::INVALID_REQUEST_FIELD_TYPE,
            format!("The field `{field}` must be a number."),
        )),
    }
}

fn whole(t: &Value, field: &str) -> Result<Option<u32>, Bad> {
    match num(t, field)? {
        None => Ok(None),
        Some(v) if v >= 0.0 && v.fract() == 0.0 && v <= f64::from(u32::MAX) => Ok(Some(v as u32)),
        Some(_) => Err((
            status::REQUEST_FIELD_OUT_OF_RANGE,
            format!("The field `{field}` must be a whole number, 0 or more."),
        )),
    }
}

/// The patch a `SetSceneItemTransform` asks for, against `item` as it is.
pub(crate) fn transform_patch(item: &SceneItem, t: &Value) -> Result<ItemPatch, Bad> {
    for f in ["scaleX", "scaleY"] {
        if let Some(v) = num(t, f)?
            && (v - 1.0).abs() > 1e-6
        {
            return Err(bad(
                f,
                "Castwright sizes items by their box; set `boundsWidth` and `boundsHeight`",
            ));
        }
    }
    if let Some(a) = whole(t, "alignment")?
        && u64::from(a) != TOP | LEFT
    {
        return Err(bad(
            "alignment",
            "Castwright positions items by their top-left corner (5)",
        ));
    }
    let mut patch = ItemPatch::default();
    let bounds = t.get("boundsType").and_then(Value::as_str);
    if bounds == Some("OBS_BOUNDS_NONE") {
        patch.transform = Some(None);
    } else {
        let fit = match bounds {
            None => None,
            Some("OBS_BOUNDS_STRETCH") => Some(Fit::Stretch),
            Some("OBS_BOUNDS_SCALE_INNER") => Some(Fit::Contain),
            Some(other) => {
                return Err(bad(
                    "boundsType",
                    &format!(
                        "{other} isn't supported; use OBS_BOUNDS_STRETCH, OBS_BOUNDS_SCALE_INNER or OBS_BOUNDS_NONE"
                    ),
                ));
            }
        };
        let anchor = match whole(t, "boundsAlignment")? {
            None => None,
            Some(b) => Some(
                bits_anchor(u64::from(b))
                    .ok_or_else(|| bad("boundsAlignment", "not an OBS alignment"))?,
            ),
        };
        let (x, y) = (num(t, "positionX")?, num(t, "positionY")?);
        let (w, h) = (num(t, "boundsWidth")?, num(t, "boundsHeight")?);
        if [x, y, w, h].iter().any(Option::is_some) || fit.is_some() || anchor.is_some() {
            let mut tr = match &item.transform {
                Some(tr) => tr.clone(),
                None => match (w, h) {
                    (Some(_), Some(_)) => Transform {
                        x: 0.0,
                        y: 0.0,
                        width: 0.0,
                        height: 0.0,
                        fit: Fit::default(),
                        anchor: Anchor::default(),
                    },
                    _ => {
                        return Err((
                            status::MISSING_REQUEST_FIELD,
                            "This item draws at its own size; give it a box with `boundsWidth` and `boundsHeight`.".into(),
                        ));
                    }
                },
            };
            if let Some(v) = x {
                tr.x = v as f32;
            }
            if let Some(v) = y {
                tr.y = v as f32;
            }
            if let Some(v) = w {
                tr.width = v as f32;
            }
            if let Some(v) = h {
                tr.height = v as f32;
            }
            if let Some(f) = fit {
                tr.fit = f;
            }
            if let Some(a) = anchor {
                tr.anchor = a;
            }
            if tr.width <= 0.0 || tr.height <= 0.0 {
                return Err((
                    status::REQUEST_FIELD_OUT_OF_RANGE,
                    "`boundsWidth` and `boundsHeight` must be more than 0.".into(),
                ));
            }
            patch.transform = Some(Some(tr));
        }
    }
    if let Some(r) = num(t, "rotation")? {
        let r = r.rem_euclid(360.0);
        if r.fract() != 0.0 || !matches!(r as u16, 0 | 90 | 180 | 270) {
            return Err(bad("rotation", "Castwright rotates by 0, 90, 180 or 270"));
        }
        patch.rotation = Some(r as u16);
    }
    let crop = (
        whole(t, "cropLeft")?,
        whole(t, "cropTop")?,
        whole(t, "cropRight")?,
        whole(t, "cropBottom")?,
    );
    if crop != (None, None, None, None) {
        let mut c = item.crop.clone();
        c.left = crop.0.unwrap_or(c.left);
        c.top = crop.1.unwrap_or(c.top);
        c.right = crop.2.unwrap_or(c.right);
        c.bottom = crop.3.unwrap_or(c.bottom);
        patch.crop = Some(c);
    }
    Ok(patch)
}

/// A scene id for a new scene called `name`: lower-case words joined by dashes, made unique.
fn new_scene_id(config: &Config, name: &str) -> Id {
    let mut base: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .split('-')
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if base.is_empty() {
        base = "scene".into();
    }
    let taken = |id: &str| config.scenes.iter().any(|s| s.id.as_str() == id);
    let mut id = base.clone();
    let mut n = 2;
    while taken(&id) {
        id = format!("{base}-{n}");
        n += 1;
    }
    Id::new(id)
}

/// An item's filters as obs-websocket names them: on ones first, then off ones, each called
/// by its kind ("Chroma Key"), with " 2", " 3"… for repeats. (name, on, filter)
fn named_filters(item: &SceneItem) -> Vec<(String, bool, &Filter)> {
    let mut seen: std::collections::BTreeMap<&str, u32> = Default::default();
    item.filters
        .iter()
        .map(|f| (true, f))
        .chain(item.filters_off.iter().map(|f| (false, f)))
        .map(|(on, f)| {
            let label = filter_label(f);
            let n = seen.entry(label).or_insert(0);
            *n += 1;
            let name = if *n == 1 {
                label.to_string()
            } else {
                format!("{label} {n}")
            };
            (name, on, f)
        })
        .collect()
}

fn filter_json(index: usize, name: &str, on: bool, f: &Filter) -> Value {
    let (kind, settings) = filter_to_obs(f);
    json!({
        "filterEnabled": on, "filterIndex": index, "filterKind": kind,
        "filterName": name, "filterSettings": settings,
    })
}

/// What OBS would call an input of this kind.
fn input_kind(k: &SourceKind) -> String {
    match k {
        SourceKind::Browser { .. } => "browser_source".into(),
        SourceKind::Image { .. } => "image_source".into(),
        SourceKind::Media { .. } => "ffmpeg_source".into(),
        SourceKind::Color { .. } => "color_source_v3".into(),
        SourceKind::V4l2 { .. } => "v4l2_input".into(),
        SourceKind::PipewireAudio { .. } => "pulse_input_capture".into(),
        // obs-pipewire-audio-capture's per-app source.
        SourceKind::AppAudio { .. } => "pipewire_audio_application_capture".into(),
        SourceKind::Camera { .. } => "av_capture_input".into(),
        SourceKind::Screen { .. } => "screen_capture".into(),
        SourceKind::AudioInput { .. } => "coreaudio_input_capture".into(),
        SourceKind::WindowCapture { .. } => "pipewire-window-capture-source".into(),
        SourceKind::Text { .. } => "text_ft2_source_v2".into(),
        other => serde_json::to_value(other)
            .ok()
            .and_then(|v| v["kind"].as_str().map(str::to_string))
            .unwrap_or_default(),
    }
}

/// A source's settings: its kind's own fields (`url`, `width`… for a browser page).
fn input_settings(k: &SourceKind) -> Value {
    let mut v = serde_json::to_value(k).unwrap_or_else(|_| json!({}));
    if let Some(o) = v.as_object_mut() {
        o.remove("kind");
    }
    v
}

/// Merge one JSON object into another, key by key (OBS's `overlay`).
fn overlay(base: &mut Value, over: &Value) {
    if let (Some(b), Some(o)) = (base.as_object_mut(), over.as_object()) {
        for (k, v) in o {
            b.insert(k.clone(), v.clone());
        }
    }
}

impl AppState {
    fn edit_config(&self) -> Result<Config, Bad> {
        self.editor.as_ref().map(|e| e.config()).ok_or((
            status::REQUEST_PROCESSING_FAILED,
            "This engine has no editable config.".into(),
        ))
    }

    /// Apply one op; a refusal comes back as OBS's "processing failed" with the reason.
    async fn obs_apply(&self, op: Op) -> Result<(), Bad> {
        self.edit(Edit::Apply(Box::new(op)))
            .await
            .map(|_| ())
            .map_err(|e| (status::REQUEST_PROCESSING_FAILED, e.message))
    }

    /// The scene a request names by `field` (`sceneName`, or its uuid twin), in `config`.
    fn named_scene<'c>(
        &self,
        config: &'c Config,
        data: &Value,
        field: &str,
    ) -> Result<&'c Scene, Bad> {
        let uuid_field = field.replace("Name", "Uuid");
        let name = data.get(field).and_then(Value::as_str);
        let uuid = data.get(&uuid_field).and_then(Value::as_str);
        if name.is_none() && uuid.is_none() {
            return Err((
                status::MISSING_REQUEST_FIELD,
                format!("Your request is missing the `{field}` field."),
            ));
        }
        config
            .scenes
            .iter()
            .find(|s| uuid == Some(s.id.as_str()))
            .or_else(|| config.scenes.iter().find(|s| name == Some(s.name.as_str())))
            .or_else(|| config.scenes.iter().find(|s| name == Some(s.id.as_str())))
            .ok_or_else(|| {
                (
                    status::RESOURCE_NOT_FOUND,
                    format!("No scene `{}`.", name.or(uuid).unwrap_or_default()),
                )
            })
    }

    /// The item a request's `sceneItemId` names: its index in the scene.
    fn named_item(scene: &Scene, data: &Value) -> Result<usize, Bad> {
        let id = match data.get("sceneItemId") {
            None => {
                return Err((
                    status::MISSING_REQUEST_FIELD,
                    "Your request is missing the `sceneItemId` field.".into(),
                ));
            }
            Some(v) => v.as_u64().ok_or((
                status::INVALID_REQUEST_FIELD_TYPE,
                "The field `sceneItemId` must be a whole number.".to_string(),
            ))?,
        };
        let index = (id as usize).wrapping_sub(1);
        if index < scene.items.len() {
            Ok(index)
        } else {
            Err((
                status::RESOURCE_NOT_FOUND,
                format!("No scene item with id {id} in that scene."),
            ))
        }
    }

    /// A source or scene by `sourceName`/`sourceUuid`: what a new item shows.
    fn named_target(config: &Config, data: &Value) -> Result<SceneItem, Bad> {
        let name = data.get("sourceName").and_then(Value::as_str);
        let uuid = data.get("sourceUuid").and_then(Value::as_str);
        let is = |id: &Id, n: &str| Some(id.as_str()) == uuid || Some(n) == name;
        let (source, scene) = if let Some(s) = config.sources.iter().find(|s| is(&s.id, &s.name)) {
            (Some(s.id.clone()), None)
        } else if let Some(s) = config.scenes.iter().find(|s| is(&s.id, &s.name)) {
            (None, Some(s.id.clone()))
        } else if name.is_none() && uuid.is_none() {
            return Err((
                status::MISSING_REQUEST_FIELD,
                "Your request is missing the `sourceName` field.".into(),
            ));
        } else {
            return Err((
                status::RESOURCE_NOT_FOUND,
                format!("No source `{}`.", name.or(uuid).unwrap_or_default()),
            ));
        };
        Ok(SceneItem {
            fallback: None,
            source,
            scene,
            transform: None,
            crop: Default::default(),
            rotation: 0,
            alpha: 1.0,
            visible: data
                .get("sceneItemEnabled")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            filters: Vec::new(),
            filters_off: Vec::new(),
            locked: false,
            name: None,
            extra: toml::Table::new(),
        })
    }

    /// The input a request names (`inputName` or `inputUuid`).
    fn named_input<'c>(config: &'c Config, data: &Value) -> Result<&'c Source, Bad> {
        let name = data.get("inputName").and_then(Value::as_str);
        let uuid = data.get("inputUuid").and_then(Value::as_str);
        if name.is_none() && uuid.is_none() {
            return Err((
                status::MISSING_REQUEST_FIELD,
                "Your request is missing the `inputName` field.".into(),
            ));
        }
        config
            .sources
            .iter()
            .find(|s| Some(s.id.as_str()) == uuid)
            .or_else(|| {
                config
                    .sources
                    .iter()
                    .find(|s| Some(s.name.as_str()) == name)
            })
            .or_else(|| config.sources.iter().find(|s| Some(s.id.as_str()) == name))
            .ok_or_else(|| {
                (
                    status::RESOURCE_NOT_FOUND,
                    format!("No input `{}`.", name.or(uuid).unwrap_or_default()),
                )
            })
    }

    /// The source a filter request names, and the first item showing it: whose filters the
    /// source's are, as OBS sees them.
    fn filter_owner<'c>(
        config: &'c Config,
        data: &Value,
    ) -> Result<(&'c Source, Option<&'c SceneItem>), Bad> {
        let mut d = data.clone();
        if let Some(o) = d.as_object_mut() {
            if let Some(n) = o.get("sourceName").cloned() {
                o.insert("inputName".into(), n);
            }
            if let Some(u) = o.get("sourceUuid").cloned() {
                o.insert("inputUuid".into(), u);
            }
        }
        let source = Self::named_input(config, &d).map_err(|(c, m)| {
            (
                c,
                m.replace("inputName", "sourceName")
                    .replace("input", "source"),
            )
        })?;
        let item = config
            .scenes
            .iter()
            .flat_map(|s| &s.items)
            .find(|i| i.source.as_ref() == Some(&source.id));
        Ok((source, item))
    }

    /// The editing requests. `None`: not one of them.
    pub(crate) async fn obs_edit(&self, kind: &str, data: &Value) -> Option<ObsReply> {
        let reply = match kind {
            "GetSceneItemTransform" => (|| {
                let config = self.edit_config()?;
                let scene = self.named_scene(&config, data, "sceneName")?;
                let i = Self::named_item(scene, data)?;
                Ok(Some(
                    json!({ "sceneItemTransform": obs_transform(&scene.items[i]) }),
                ))
            })(),
            "SetSceneItemTransform" => {
                let op = (|| {
                    let config = self.edit_config()?;
                    let scene = self.named_scene(&config, data, "sceneName")?;
                    let index = Self::named_item(scene, data)?;
                    let t = data.get("sceneItemTransform").ok_or((
                        status::MISSING_REQUEST_FIELD,
                        "Your request is missing the `sceneItemTransform` field.".to_string(),
                    ))?;
                    let patch = transform_patch(&scene.items[index], t)?;
                    Ok(Op::SetItem {
                        scene: scene.id.clone(),
                        index,
                        patch,
                    })
                })();
                match op {
                    Ok(op) => self.obs_apply(op).await.map(|()| None),
                    Err(e) => Err(e),
                }
            }
            "GetSceneItemIndex" => (|| {
                let config = self.edit_config()?;
                let scene = self.named_scene(&config, data, "sceneName")?;
                let i = Self::named_item(scene, data)?;
                Ok(Some(json!({ "sceneItemIndex": i })))
            })(),
            "SetSceneItemIndex" => {
                let op = (|| {
                    let config = self.edit_config()?;
                    let scene = self.named_scene(&config, data, "sceneName")?;
                    let from = Self::named_item(scene, data)?;
                    let to = whole(data, "sceneItemIndex")?.ok_or((
                        status::MISSING_REQUEST_FIELD,
                        "Your request is missing the `sceneItemIndex` field.".to_string(),
                    ))? as usize;
                    if to >= scene.items.len() {
                        return Err((
                            status::REQUEST_FIELD_OUT_OF_RANGE,
                            format!("That scene has {} items.", scene.items.len()),
                        ));
                    }
                    Ok(Op::MoveItem {
                        scene: scene.id.clone(),
                        from,
                        to,
                    })
                })();
                match op {
                    Ok(op) => self.obs_apply(op).await.map(|()| None),
                    Err(e) => Err(e),
                }
            }
            "CreateSceneItem" | "DuplicateSceneItem" => {
                let op = (|| {
                    let config = self.edit_config()?;
                    let (scene, item) = if kind == "CreateSceneItem" {
                        let scene = self.named_scene(&config, data, "sceneName")?;
                        (scene, Self::named_target(&config, data)?)
                    } else {
                        let from = self.named_scene(&config, data, "sceneName")?;
                        let item = from.items[Self::named_item(from, data)?].clone();
                        let to = if data.get("destinationSceneName").is_some()
                            || data.get("destinationSceneUuid").is_some()
                        {
                            self.named_scene(&config, data, "destinationSceneName")?
                        } else {
                            from
                        };
                        (to, item)
                    };
                    let index = scene.items.len();
                    Ok((
                        index,
                        Op::AddItem {
                            scene: scene.id.clone(),
                            index,
                            item,
                        },
                    ))
                })();
                match op {
                    Ok((index, op)) => self
                        .obs_apply(op)
                        .await
                        .map(|()| Some(json!({ "sceneItemId": index + 1 }))),
                    Err(e) => Err(e),
                }
            }
            "RemoveSceneItem" => {
                let op = (|| {
                    let config = self.edit_config()?;
                    let scene = self.named_scene(&config, data, "sceneName")?;
                    let index = Self::named_item(scene, data)?;
                    Ok(Op::RemoveItem {
                        scene: scene.id.clone(),
                        index,
                    })
                })();
                match op {
                    Ok(op) => self.obs_apply(op).await.map(|()| None),
                    Err(e) => Err(e),
                }
            }
            "CreateScene" => {
                let op = (|| {
                    let config = self.edit_config()?;
                    let name = data.get("sceneName").and_then(Value::as_str).ok_or((
                        status::MISSING_REQUEST_FIELD,
                        "Your request is missing the `sceneName` field.".to_string(),
                    ))?;
                    if config.scenes.iter().any(|s| s.name == name) {
                        return Err((
                            status::INVALID_REQUEST_FIELD,
                            format!("A scene called `{name}` already exists."),
                        ));
                    }
                    let id = new_scene_id(&config, name);
                    Ok((
                        id.clone(),
                        Op::AddScene {
                            index: config.scenes.len(),
                            scene: Scene {
                                id,
                                name: name.to_string(),
                                items: Vec::new(),
                                profiles: Vec::new(),
                                transition: None,
                                switch: Vec::new(),
                                extra: toml::Table::new(),
                            },
                        },
                    ))
                })();
                match op {
                    Ok((id, op)) => self
                        .obs_apply(op)
                        .await
                        .map(|()| Some(json!({ "sceneUuid": id }))),
                    Err(e) => Err(e),
                }
            }
            "RemoveScene" => {
                let op = (|| {
                    let config = self.edit_config()?;
                    let scene = self.named_scene(&config, data, "sceneName")?;
                    Ok(Op::RemoveScene {
                        id: scene.id.clone(),
                    })
                })();
                match op {
                    Ok(op) => self.obs_apply(op).await.map(|()| None),
                    Err(e) => Err(e),
                }
            }
            "SetSceneName" => {
                let op = (|| {
                    let config = self.edit_config()?;
                    let scene = self.named_scene(&config, data, "sceneName")?;
                    let name = data.get("newSceneName").and_then(Value::as_str).ok_or((
                        status::MISSING_REQUEST_FIELD,
                        "Your request is missing the `newSceneName` field.".to_string(),
                    ))?;
                    if config
                        .scenes
                        .iter()
                        .any(|s| s.name == name && s.id != scene.id)
                    {
                        return Err((
                            status::INVALID_REQUEST_FIELD,
                            format!("A scene called `{name}` already exists."),
                        ));
                    }
                    Ok(Op::RenameScene {
                        id: scene.id.clone(),
                        name: name.to_string(),
                    })
                })();
                match op {
                    Ok(op) => self.obs_apply(op).await.map(|()| None),
                    Err(e) => Err(e),
                }
            }
            "GetSourceFilterList" => (|| {
                let config = self.edit_config()?;
                let (_, item) = Self::filter_owner(&config, data)?;
                let list: Vec<Value> = item
                    .map(|it| {
                        named_filters(it)
                            .into_iter()
                            .enumerate()
                            .map(|(i, (n, on, f))| filter_json(i, &n, on, f))
                            .collect()
                    })
                    .unwrap_or_default();
                Ok(Some(json!({ "filters": list })))
            })(),
            "GetSourceFilter" => (|| {
                let config = self.edit_config()?;
                let (_, item) = Self::filter_owner(&config, data)?;
                let name = str_req(data, "filterName")?;
                let found = item.and_then(|it| {
                    named_filters(it)
                        .into_iter()
                        .enumerate()
                        .find(|(_, (n, ..))| n == name)
                        .map(|(i, (n, on, f))| filter_json(i, &n, on, f))
                });
                let mut f = found.ok_or_else(|| no_filter(name))?;
                if let Some(o) = f.as_object_mut() {
                    o.remove("filterName");
                }
                Ok(Some(f))
            })(),
            "SetSourceFilterSettings" | "SetSourceFilterEnabled" => {
                let planned = (|| {
                    let config = self.edit_config()?;
                    let (source, _) = Self::filter_owner(&config, data)?;
                    let name = str_req(data, "filterName")?.to_string();
                    let enable = if kind == "SetSourceFilterEnabled" {
                        Some(data.get("filterEnabled").and_then(Value::as_bool).ok_or((
                            status::MISSING_REQUEST_FIELD,
                            "Your request is missing the `filterEnabled` field.".to_string(),
                        ))?)
                    } else {
                        None
                    };
                    let settings = if enable.is_none() {
                        Some(
                            data.get("filterSettings")
                                .filter(|v| v.is_object())
                                .ok_or((
                                    status::MISSING_REQUEST_FIELD,
                                    "Your request is missing the `filterSettings` field."
                                        .to_string(),
                                ))?,
                        )
                    } else {
                        None
                    };
                    let keep = data.get("overlay").and_then(Value::as_bool).unwrap_or(true);
                    let mut ops = Vec::new();
                    let mut result: Option<(bool, Filter)> = None;
                    for scene in &config.scenes {
                        for (index, it) in scene.items.iter().enumerate() {
                            if it.source.as_ref() != Some(&source.id) {
                                continue;
                            }
                            let named = named_filters(it);
                            let Some(pos) = named.iter().position(|(n, ..)| *n == name) else {
                                continue;
                            };
                            let (_, on, f) = &named[pos];
                            let (on, f) = (*on, (*f).clone());
                            let new = match settings {
                                Some(st) => {
                                    let (obs_kind, mut base) = filter_to_obs(&f);
                                    if !keep {
                                        base = json!({});
                                    }
                                    overlay(&mut base, st);
                                    filter_from_obs(obs_kind, &base).ok_or((
                                        status::INVALID_REQUEST_FIELD,
                                        "Those settings don't make a filter.".to_string(),
                                    ))?
                                }
                                None => f.clone(),
                            };
                            let now_on = enable.unwrap_or(on);
                            let mut filters = it.filters.clone();
                            let mut off = it.filters_off.clone();
                            // Replace in place when it stays where it is, else move it across.
                            if on {
                                filters.remove(pos);
                            } else {
                                off.remove(pos - it.filters.len());
                            }
                            match (on, now_on) {
                                (true, true) => filters.insert(pos, new.clone()),
                                (false, false) => off.insert(pos - it.filters.len(), new.clone()),
                                (_, true) => filters.push(new.clone()),
                                (_, false) => off.push(new.clone()),
                            }
                            result.get_or_insert((now_on, new));
                            ops.push(Op::SetItem {
                                scene: scene.id.clone(),
                                index,
                                patch: ItemPatch {
                                    filters: Some(filters),
                                    filters_off: Some(off),
                                    ..ItemPatch::default()
                                },
                            });
                        }
                    }
                    let (on, filter) = result.ok_or_else(|| no_filter(&name))?;
                    Ok((source.clone(), name, on, filter, Op::Batch { ops }))
                })();
                match planned {
                    Ok((source, name, on, filter, op)) => {
                        let r = self.obs_apply(op).await;
                        if r.is_ok() {
                            let event = if kind == "SetSourceFilterEnabled" {
                                json!({ "sourceName": source.name, "filterName": name, "filterEnabled": on })
                            } else {
                                json!({ "sourceName": source.name, "filterName": name, "filterSettings": filter_to_obs(&filter).1 })
                            };
                            self.emit(
                                if kind == "SetSourceFilterEnabled" {
                                    "obs.filter.enabled"
                                } else {
                                    "obs.filter.settings"
                                },
                                event,
                            );
                        }
                        r.map(|()| None)
                    }
                    Err(e) => Err(e),
                }
            }
            "GetInputSettings" => (|| {
                let config = self.edit_config()?;
                let source = Self::named_input(&config, data)?;
                Ok(Some(json!({
                    "inputSettings": input_settings(&source.kind),
                    "inputKind": input_kind(&source.kind),
                })))
            })(),
            "SetInputSettings" => {
                let op = (|| {
                    let config = self.edit_config()?;
                    let source = Self::named_input(&config, data)?;
                    let st = data.get("inputSettings").filter(|v| v.is_object()).ok_or((
                        status::MISSING_REQUEST_FIELD,
                        "Your request is missing the `inputSettings` field.".to_string(),
                    ))?;
                    let keep = data.get("overlay").and_then(Value::as_bool).unwrap_or(true);
                    let mut merged = if keep {
                        input_settings(&source.kind)
                    } else {
                        json!({})
                    };
                    overlay(&mut merged, st);
                    let kind_tag = serde_json::to_value(&source.kind)
                        .ok()
                        .and_then(|v| v.get("kind").cloned())
                        .unwrap_or(Value::Null);
                    merged["kind"] = kind_tag;
                    let kind: SourceKind = serde_json::from_value(merged).map_err(|e| {
                        (
                            status::INVALID_REQUEST_FIELD,
                            format!("Those settings don't fit this input: {e}"),
                        )
                    })?;
                    Ok(Op::SetSource {
                        source: Source {
                            kind,
                            ..source.clone()
                        },
                    })
                })();
                match op {
                    Ok(op) => self.obs_apply(op).await.map(|()| None),
                    Err(e) => Err(e),
                }
            }
            _ => return None,
        };
        Some(reply)
    }

    /// The filter events obs-websocket requests announce.
    pub(crate) fn obs_filter_event(
        event: &str,
        data: &Value,
    ) -> Option<(&'static str, u32, Value)> {
        match event {
            "obs.filter.settings" => {
                Some(("SourceFilterSettingsChanged", intent::FILTERS, data.clone()))
            }
            "obs.filter.enabled" => Some((
                "SourceFilterEnableStateChanged",
                intent::FILTERS,
                data.clone(),
            )),
            _ => None,
        }
    }

    /// A `scene.edited` event as OBS events: (type, intent bit, data).
    pub(crate) fn obs_edit_events(&self, data: &Value) -> Vec<(&'static str, u32, Value)> {
        let op = &data["change"]["op"];
        let Some(kind) = op["op"].as_str() else {
            return Vec::new();
        };
        let config = self.editor.as_ref().map(|e| e.config());
        let scene_name = |id: &str| {
            config
                .as_ref()
                .and_then(|c| c.scenes.iter().find(|s| s.id.as_str() == id))
                .map_or_else(|| id.to_string(), |s| s.name.clone())
        };
        let scene = op["scene"].as_str().unwrap_or_default();
        let at = |name: &str| json!({ "sceneName": scene_name(name), "sceneUuid": name });
        let with = |mut base: Value, extra: Value| {
            if let (Some(b), Some(e)) = (base.as_object_mut(), extra.as_object()) {
                b.extend(e.clone());
            }
            base
        };
        let item = |index: u64| {
            config
                .as_ref()?
                .scenes
                .iter()
                .find(|s| s.id.as_str() == scene)?
                .items
                .get(index as usize)
                .cloned()
        };
        let mut out = Vec::new();
        match kind {
            "set-item" => {
                let index = op["index"].as_u64().unwrap_or_default();
                if ["transform", "crop", "rotation"]
                    .iter()
                    .any(|f| op.get(*f).is_some())
                    && let Some(it) = item(index)
                {
                    out.push((
                        "SceneItemTransformChanged",
                        intent::SCENE_ITEMS,
                        with(
                            at(scene),
                            json!({ "sceneItemId": index + 1, "sceneItemTransform": obs_transform(&it) }),
                        ),
                    ));
                }
                if let Some(v) = op.get("visible") {
                    out.push((
                        "SceneItemEnableStateChanged",
                        intent::SCENE_ITEMS,
                        with(
                            at(scene),
                            json!({ "sceneItemId": index + 1, "sceneItemEnabled": v }),
                        ),
                    ));
                }
            }
            "move-item" => {
                let count = config
                    .as_ref()
                    .and_then(|c| c.scenes.iter().find(|s| s.id.as_str() == scene))
                    .map_or(0, |s| s.items.len());
                let items: Vec<Value> = (0..count)
                    .map(|i| json!({ "sceneItemId": i + 1, "sceneItemIndex": i }))
                    .collect();
                out.push((
                    "SceneItemListReindexed",
                    intent::SCENE_ITEMS,
                    with(at(scene), json!({ "sceneItems": items })),
                ));
            }
            "add-item" => {
                let index = op["index"].as_u64().unwrap_or_default();
                let target = op["item"]["source"]
                    .as_str()
                    .or(op["item"]["scene"].as_str())
                    .unwrap_or_default();
                out.push((
                    "SceneItemCreated",
                    intent::SCENE_ITEMS,
                    with(
                        at(scene),
                        json!({
                            "sourceName": self.input_or_scene_name(target, config.as_ref()),
                            "sourceUuid": target,
                            "sceneItemId": index + 1,
                            "sceneItemIndex": index,
                        }),
                    ),
                ));
            }
            "remove-item" => {
                let index = op["index"].as_u64().unwrap_or_default();
                out.push((
                    "SceneItemRemoved",
                    intent::SCENE_ITEMS,
                    with(
                        at(scene),
                        json!({ "sourceName": null, "sourceUuid": null, "sceneItemId": index + 1 }),
                    ),
                ));
            }
            "add-scene" | "duplicate-scene" => {
                let id = op["scene"]["id"]
                    .as_str()
                    .or(op["new_id"].as_str())
                    .unwrap_or_default();
                out.push((
                    "SceneCreated",
                    intent::SCENES,
                    with(at(id), json!({ "isGroup": false })),
                ));
            }
            "remove-scene" => {
                let id = op["id"].as_str().unwrap_or_default();
                out.push((
                    "SceneRemoved",
                    intent::SCENES,
                    json!({ "sceneName": id, "sceneUuid": id, "isGroup": false }),
                ));
            }
            "set-source" => {
                let id = op["source"]["id"].as_str().unwrap_or_default();
                if let Some(src) = config
                    .as_ref()
                    .and_then(|c| c.sources.iter().find(|s| s.id.as_str() == id))
                {
                    out.push((
                        "InputSettingsChanged",
                        intent::INPUTS,
                        json!({ "inputName": src.name, "inputUuid": id, "inputSettings": input_settings(&src.kind) }),
                    ));
                }
            }
            "rename-scene" => {
                let id = op["id"].as_str().unwrap_or_default();
                out.push((
                    "SceneNameChanged",
                    intent::SCENES,
                    json!({ "sceneUuid": id, "oldSceneName": null, "sceneName": op["name"] }),
                ));
            }
            _ => {}
        }
        out
    }

    fn input_or_scene_name(&self, id: &str, config: Option<&Config>) -> String {
        config
            .and_then(|c| {
                c.sources
                    .iter()
                    .find(|s| s.id.as_str() == id)
                    .map(|s| s.name.clone())
                    .or_else(|| {
                        c.scenes
                            .iter()
                            .find(|s| s.id.as_str() == id)
                            .map(|s| s.name.clone())
                    })
            })
            .unwrap_or_else(|| id.to_string())
    }
}
