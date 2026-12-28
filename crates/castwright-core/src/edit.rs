// SPDX-License-Identifier: AGPL-3.0-or-later
//! Live editing: typed operations on a config, each with an exact inverse, an undo/redo
//! history every client shares, and an atomic save after each change.
//!
//! Ops apply to the config as written in its file, not the copy with resolved paths, so a
//! save never rewrites a relative media, mask or LUT path as an absolute one. The engine
//! runs [`Document::resolved`].

use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};

use crate::audio::Guest;
use crate::config::{Config, ConfigError, Problem};
use crate::model::{Crop, Fallback, Filter, Id, Scene, SceneItem, Source, Transform};

/// One edit. Item and scene positions are bottom-to-top indices, as in the config.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum Op {
    /// Change some of an item's settings; fields left out stay as they are.
    SetItem {
        scene: Id,
        index: usize,
        #[serde(flatten)]
        patch: ItemPatch,
    },
    /// Move an item to another position in its scene.
    MoveItem {
        scene: Id,
        from: usize,
        to: usize,
    },
    AddItem {
        scene: Id,
        index: usize,
        item: SceneItem,
    },
    RemoveItem {
        scene: Id,
        index: usize,
    },
    AddScene {
        index: usize,
        scene: Scene,
    },
    RemoveScene {
        id: Id,
    },
    /// Change a scene's display name. Its id, which items and the config refer to, stays.
    RenameScene {
        id: Id,
        name: String,
    },
    /// Copy a scene, items and all, to just above the original.
    DuplicateScene {
        id: Id,
        new_id: Id,
        name: String,
    },
    AddSource {
        index: usize,
        source: Source,
    },
    RemoveSource {
        id: Id,
    },
    /// Replace the source with the same id.
    SetSource {
        source: Source,
    },
    /// Make another rig profile active ([`crate::profiles`]). `null` is the default one (the
    /// first). The engine refuses it while on air or recording.
    SwitchProfile {
        #[serde(default)]
        profile: Option<Id>,
    },
    /// Set up the guest send, `[audio.guest]` (#484), on a config without one. Its level, mute
    /// and strips change through the mixer after that (`audio.guest.set`, a strip's `sends`).
    AddGuest {
        guest: Guest,
    },
    RemoveGuest,
    /// Several ops as one change: they apply in order, all or none, and undo together.
    Batch {
        ops: Vec<Op>,
    },
    /// Replace the event rules, `[[alerts.actions]]` (#683), as a whole. Admin only: the API
    /// takes it from `stream-events.actions.set`, never from `edit.apply`
    /// ([`Op::admin_only`]).
    SetEventActions {
        rules: Vec<crate::event_actions::ActionRule>,
    },
}

/// The item settings a [`Op::SetItem`] changes. `None` leaves a setting alone; a
/// `transform` of `null` clears it (the source draws at its own size).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ItemPatch {
    /// The layer's label; `null` clears it (it goes by its source's name again).
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub name: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub transform: Option<Option<Transform>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crop: Option<Crop>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotation: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alpha: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visible: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filters: Option<Vec<Filter>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filters_off: Option<Vec<Filter>>,
    /// What the item shows while its source is offline; `null` clears it (the source's own
    /// fallback, if any, applies again).
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub fallback: Option<Option<Fallback>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked: Option<bool>,
}

/// A key that's present, even as `null`, is `Some`.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(d).map(Some)
}

impl ItemPatch {
    /// Apply to `item`, returning the patch that puts it back.
    fn apply(self, item: &mut SceneItem) -> ItemPatch {
        fn swap<T>(new: Option<T>, field: &mut T) -> Option<T> {
            new.map(|v| std::mem::replace(field, v))
        }
        ItemPatch {
            name: swap(self.name, &mut item.name),
            transform: swap(self.transform, &mut item.transform),
            crop: swap(self.crop, &mut item.crop),
            rotation: swap(self.rotation, &mut item.rotation),
            alpha: swap(self.alpha, &mut item.alpha),
            visible: swap(self.visible, &mut item.visible),
            filters: swap(self.filters, &mut item.filters),
            filters_off: swap(self.filters_off, &mut item.filters_off),
            fallback: swap(self.fallback, &mut item.fallback),
            locked: swap(self.locked, &mut item.locked),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum EditError {
    #[error("no scene `{0}`")]
    NoScene(Id),
    #[error("no source `{0}`")]
    NoSource(Id),
    #[error("scene `{scene}` has no item {index}")]
    NoItem { scene: Id, index: usize },
    #[error("position {index} is past the end ({len})")]
    Position { index: usize, len: usize },
    #[error("the edit would leave the config invalid: {}", list(.0))]
    Invalid(Vec<Problem>),
    #[error("nothing to {0}")]
    Empty(&'static str),
    #[error("this config has no profiles")]
    NoProfiles,
    #[error("there's a guest send already")]
    HasGuest,
    #[error("no guest send")]
    NoGuest,
    #[error("no profile `{0}`")]
    NoProfile(Id),
    /// The running engine can't take the change.
    #[error("{0}")]
    Refused(String),
    #[error(transparent)]
    Config(#[from] ConfigError),
}

fn list(problems: &[Problem]) -> String {
    problems
        .iter()
        .map(|p| p.to_string())
        .collect::<Vec<_>>()
        .join("; ")
}

fn scene_mut<'a>(c: &'a mut Config, id: &Id) -> Result<&'a mut Scene, EditError> {
    c.scenes
        .iter_mut()
        .find(|s| &s.id == id)
        .ok_or_else(|| EditError::NoScene(id.clone()))
}

fn check_item(scene: &Scene, index: usize) -> Result<(), EditError> {
    if index < scene.items.len() {
        Ok(())
    } else {
        Err(EditError::NoItem {
            scene: scene.id.clone(),
            index,
        })
    }
}

fn check_insert(index: usize, len: usize) -> Result<(), EditError> {
    if index <= len {
        Ok(())
    } else {
        Err(EditError::Position { index, len })
    }
}

impl Op {
    /// Whether this op (or one in its batch) changes something a `scenes:edit` token mustn't:
    /// the event rules, which fire plugin actions.
    pub fn admin_only(&self) -> bool {
        match self {
            Op::SetEventActions { .. } => true,
            Op::Batch { ops } => ops.iter().any(Op::admin_only),
            _ => false,
        }
    }

    /// Apply to `config` and return the op that undoes it. On error `config` is unchanged:
    /// the op runs on a copy, and the copy must still validate.
    pub fn apply(self, config: &mut Config) -> Result<Op, EditError> {
        let mut next = config.clone();
        let inverse = self.apply_unchecked(&mut next)?;
        let problems = next.validate();
        if !problems.is_empty() {
            return Err(EditError::Invalid(problems));
        }
        *config = next;
        Ok(inverse)
    }

    fn apply_unchecked(self, c: &mut Config) -> Result<Op, EditError> {
        Ok(match self {
            Op::SetItem {
                scene,
                index,
                patch,
            } => {
                let s = scene_mut(c, &scene)?;
                check_item(s, index)?;
                let patch = patch.apply(&mut s.items[index]);
                Op::SetItem {
                    scene,
                    index,
                    patch,
                }
            }
            Op::MoveItem { scene, from, to } => {
                let s = scene_mut(c, &scene)?;
                check_item(s, from)?;
                check_item(s, to)?;
                let item = s.items.remove(from);
                s.items.insert(to, item);
                Op::MoveItem {
                    scene,
                    from: to,
                    to: from,
                }
            }
            Op::AddItem { scene, index, item } => {
                let s = scene_mut(c, &scene)?;
                check_insert(index, s.items.len())?;
                s.items.insert(index, item);
                Op::RemoveItem { scene, index }
            }
            Op::RemoveItem { scene, index } => {
                let s = scene_mut(c, &scene)?;
                check_item(s, index)?;
                let item = s.items.remove(index);
                Op::AddItem { scene, index, item }
            }
            Op::AddScene { index, scene } => {
                check_insert(index, c.scenes.len())?;
                let id = scene.id.clone();
                c.scenes.insert(index, scene);
                Op::RemoveScene { id }
            }
            Op::RemoveScene { id } => {
                let index = c
                    .scenes
                    .iter()
                    .position(|s| s.id == id)
                    .ok_or(EditError::NoScene(id))?;
                let scene = c.scenes.remove(index);
                Op::AddScene { index, scene }
            }
            Op::RenameScene { id, name } => {
                let s = scene_mut(c, &id)?;
                let name = std::mem::replace(&mut s.name, name);
                Op::RenameScene { id, name }
            }
            Op::DuplicateScene { id, new_id, name } => {
                let index = c
                    .scenes
                    .iter()
                    .position(|s| s.id == id)
                    .ok_or(EditError::NoScene(id))?;
                let mut copy = c.scenes[index].clone();
                copy.id = new_id.clone();
                copy.name = name;
                c.scenes.insert(index + 1, copy);
                Op::RemoveScene { id: new_id }
            }
            Op::AddSource { index, source } => {
                check_insert(index, c.sources.len())?;
                let id = source.id.clone();
                c.sources.insert(index, source);
                Op::RemoveSource { id }
            }
            Op::RemoveSource { id } => {
                let index = c
                    .sources
                    .iter()
                    .position(|s| s.id == id)
                    .ok_or(EditError::NoSource(id))?;
                let source = c.sources.remove(index);
                Op::AddSource { index, source }
            }
            Op::SetSource { source } => {
                let slot = c
                    .sources
                    .iter_mut()
                    .find(|s| s.id == source.id)
                    .ok_or_else(|| EditError::NoSource(source.id.clone()))?;
                let old = std::mem::replace(slot, source);
                Op::SetSource { source: old }
            }
            Op::SwitchProfile { profile } => {
                if c.profiles.is_empty() {
                    return Err(EditError::NoProfiles);
                }
                if let Some(id) = &profile
                    && c.profile(id).is_none()
                {
                    return Err(EditError::NoProfile(id.clone()));
                }
                let old = std::mem::replace(&mut c.active_profile, profile);
                Op::SwitchProfile { profile: old }
            }
            Op::AddGuest { guest } => {
                if c.audio.guest.is_some() {
                    return Err(EditError::HasGuest);
                }
                c.audio.guest = Some(guest);
                Op::RemoveGuest
            }
            Op::RemoveGuest => Op::AddGuest {
                guest: c.audio.guest.take().ok_or(EditError::NoGuest)?,
            },
            Op::Batch { ops } => {
                let mut inverses = Vec::with_capacity(ops.len());
                for op in ops {
                    inverses.push(op.apply_unchecked(c)?);
                }
                inverses.reverse();
                Op::Batch { ops: inverses }
            }
            Op::SetEventActions { rules } => {
                let old = std::mem::replace(&mut c.alerts.actions, rules);
                Op::SetEventActions { rules: old }
            }
        })
    }
}

/// An applied change, as clients hear about it: `seq` counts every change to the document,
/// undos and redos included.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Change {
    pub seq: u64,
    /// What was done to the config: for an undo, the inverse of the op it undid.
    pub op: Op,
    pub kind: ChangeKind,
    /// Why the change wasn't saved, if it wasn't. It still applies to the running engine.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub save_error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeKind {
    Edit,
    Undo,
    Redo,
}

/// How many edits undo reaches back.
pub const HISTORY: usize = 200;

/// The engine's editable config: where it's saved, and its undo history.
#[derive(Debug)]
pub struct Document {
    path: Option<PathBuf>,
    config: Config,
    /// (op as done, its inverse), oldest first.
    undo: Vec<(Op, Op)>,
    redo: Vec<(Op, Op)>,
    seq: u64,
}

impl Document {
    /// Load `path` for editing; every change saves back to it.
    pub fn open(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Io {
            path: path.display().to_string(),
            source,
        })?;
        Ok(Self {
            path: Some(path.to_path_buf()),
            ..Self::unsaved(Config::from_toml(&text)?)
        })
    }

    /// A document with nowhere to save (an engine started without a config file).
    pub fn unsaved(config: Config) -> Self {
        Self {
            path: None,
            config,
            undo: Vec::new(),
            redo: Vec::new(),
            seq: 0,
        }
    }

    /// The config as written in its file.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Where it's saved; `None` for an engine started without a config file.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Change the config in place, outside the edit history and without saving: for a
    /// change saved to the file another way, like the mixer's (#606).
    pub fn patch(&mut self, f: impl FnOnce(&mut Config)) {
        f(&mut self.config);
    }

    /// The config the engine runs: relative file paths resolved against the file's folder.
    pub fn resolved(&self) -> Config {
        self.resolve(self.config.clone())
    }

    fn resolve(&self, mut c: Config) -> Config {
        if let Some(dir) = self.path.as_deref().and_then(Path::parent) {
            c.resolve_paths(dir);
        }
        c
    }

    pub fn seq(&self) -> u64 {
        self.seq
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// Apply an edit, record it for undo and save. A new edit clears the redo stack.
    pub fn apply(&mut self, op: Op) -> Result<Change, EditError> {
        self.apply_with(op, |_| Ok(()))
    }

    /// Undo the latest edit.
    pub fn undo(&mut self) -> Result<Change, EditError> {
        self.undo_with(|_| Ok(()))
    }

    /// Redo the latest undone edit.
    pub fn redo(&mut self) -> Result<Change, EditError> {
        self.redo_with(|_| Ok(()))
    }

    /// [`Self::apply`], with `live` shown the resulting config (paths resolved) before
    /// anything is kept. If it refuses, the document is unchanged. The engine applies the
    /// change to what's running there.
    pub fn apply_with(
        &mut self,
        op: Op,
        live: impl FnOnce(&Config) -> Result<(), String>,
    ) -> Result<Change, EditError> {
        let (next, inverse) = self.trial(op.clone(), live)?;
        self.config = next;
        self.redo.clear();
        self.undo.push((op.clone(), inverse));
        if self.undo.len() > HISTORY {
            self.undo.remove(0);
        }
        Ok(self.changed(op, ChangeKind::Edit))
    }

    /// [`Self::undo`], checked by `live` like [`Self::apply_with`].
    pub fn undo_with(
        &mut self,
        live: impl FnOnce(&Config) -> Result<(), String>,
    ) -> Result<Change, EditError> {
        let (op, inverse) = self.undo.last().cloned().ok_or(EditError::Empty("undo"))?;
        let (next, _) = self.trial(inverse.clone(), live)?;
        self.config = next;
        self.undo.pop();
        self.redo.push((op, inverse.clone()));
        Ok(self.changed(inverse, ChangeKind::Undo))
    }

    /// [`Self::redo`], checked by `live` like [`Self::apply_with`].
    pub fn redo_with(
        &mut self,
        live: impl FnOnce(&Config) -> Result<(), String>,
    ) -> Result<Change, EditError> {
        let (op, inverse) = self.redo.last().cloned().ok_or(EditError::Empty("redo"))?;
        let (next, _) = self.trial(op.clone(), live)?;
        self.config = next;
        self.redo.pop();
        self.undo.push((op.clone(), inverse));
        Ok(self.changed(op, ChangeKind::Redo))
    }

    /// The config after `op`, and the op's inverse, once `live` has accepted it.
    fn trial(
        &self,
        op: Op,
        live: impl FnOnce(&Config) -> Result<(), String>,
    ) -> Result<(Config, Op), EditError> {
        let mut next = self.config.clone();
        let inverse = op.apply(&mut next)?;
        live(&self.resolve(next.clone())).map_err(EditError::Refused)?;
        Ok((next, inverse))
    }

    fn changed(&mut self, op: Op, kind: ChangeKind) -> Change {
        self.seq += 1;
        let save_error = match &self.path {
            Some(path) => save(&self.config, path).err().map(|e| e.to_string()),
            None => None,
        };
        Change {
            seq: self.seq,
            op,
            kind,
            save_error,
        }
    }
}

/// Write `config` to `path` atomically, keeping the file it replaces as `<path>.bak`. The
/// file's comments and layout survive wherever the config didn't change ([`crate::keep_layout`]).
pub fn save(config: &Config, path: &Path) -> Result<(), ConfigError> {
    let fresh = config.to_toml()?;
    // Merge into the file as it stands, keeping its comments and layout, as long as the
    // result reads back as exactly this config.
    let text = std::fs::read_to_string(path)
        .ok()
        .and_then(|old| {
            crate::keep_layout::merge(&old, &fresh, |text| {
                Config::from_toml(text).is_ok_and(|c| c == *config)
            })
        })
        .unwrap_or(fresh);
    write_atomic(path, &text)
}

/// Write `text` to `path` atomically, keeping the file it replaces as `<path>.bak`: a crash
/// mid-write never leaves a half-written file.
pub fn write_atomic(path: &Path, text: &str) -> Result<(), ConfigError> {
    use std::io::Write;
    let io = |p: &Path| {
        let path = p.display().to_string();
        move |source| ConfigError::Io { path, source }
    };
    let tmp = sibling(path, "tmp");
    let mut f = std::fs::File::create(&tmp).map_err(io(&tmp))?;
    f.write_all(text.as_bytes()).map_err(io(&tmp))?;
    f.sync_all().map_err(io(&tmp))?;
    drop(f);
    if path.exists() {
        let bak = sibling(path, "bak");
        std::fs::copy(path, &bak).map_err(io(&bak))?;
    }
    std::fs::rename(&tmp, path).map_err(io(path))
}

/// `path` with `.ext` appended: `bench.toml` → `bench.toml.bak`.
fn sibling(path: &Path, ext: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".");
    s.push(ext);
    PathBuf::from(s)
}
