// SPDX-License-Identifier: AGPL-3.0-or-later
//! Bringing imported scenes and sources into a running config (#282): the one edit that
//! replaces the scenes with the import's, or merges the import in beside them.
//!
//! The plan touches scenes and sources only. Outputs, encoders, the canvas, profiles and
//! stream types stay as they are. It is a single [`Op::Batch`], so it applies all or none,
//! saves once and undoes in one step.
//!
//! - **Replace.** The import's scenes and sources take the place of the config's. A scene the
//!   rest of the config still points at (the program scene, a profile's or a stream type's start
//!   scene, the scene on program right now) is kept, with what it shows, unless the import has
//!   one with the same id to stand in for it.
//! - **Merge.** The import's scenes and sources go in after the config's. One whose id is
//!   taken by something different gets the next free suffix: `scope-camera-2`, named
//!   "Scope Camera (2)". One that matches what's there already (suffix and all) is reused.
//!
//! Either way, applying the same import twice changes nothing the second time.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::edit::Op;
use crate::model::{Id, Scene, Source};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Replace,
    Merge,
}

/// What a plan does to one kind of thing (scenes or sources), by id.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Changes {
    /// New ids.
    pub add: Vec<Id>,
    /// Ids the import takes over with something different (replace only).
    pub replace: Vec<Id>,
    /// Ids already there exactly as the import has them.
    pub same: Vec<Id>,
    /// Ids that go away (replace only).
    pub remove: Vec<Id>,
    /// Ids a replace keeps, and why.
    pub keep: Vec<Kept>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Kept {
    pub id: Id,
    pub why: String,
}

/// Something a merge renamed because its id was taken.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Renamed {
    /// `scene` or `source`.
    pub kind: &'static str,
    pub from: Id,
    pub to: Id,
    pub name: String,
}

/// The edit an import makes, and what it does in words a client can show.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Plan {
    pub mode: Mode,
    /// Applying it would change nothing: `op` is `None`.
    pub unchanged: bool,
    pub scenes: Changes,
    pub sources: Changes,
    pub renamed: Vec<Renamed>,
    #[serde(skip)]
    pub op: Option<Op>,
}

/// Plan bringing `imported`'s scenes and sources into `current`. `on_program` is the scene on
/// program right now, which a replace keeps if the import has nothing in its place.
pub fn plan(current: &Config, imported: &Config, mode: Mode, on_program: Option<&Id>) -> Plan {
    let (sources, scenes, mut plan) = match mode {
        Mode::Replace => replace(current, imported, on_program),
        Mode::Merge => merge(current, imported),
    };
    plan.unchanged = sources == current.sources && scenes == current.scenes;
    if plan.unchanged {
        return plan;
    }
    let mut ops = Vec::new();
    match mode {
        Mode::Replace => {
            // Out with everything, in with the result: one batch, so nothing runs in between.
            ops.extend(
                current
                    .scenes
                    .iter()
                    .rev()
                    .map(|s| Op::RemoveScene { id: s.id.clone() }),
            );
            ops.extend(
                current
                    .sources
                    .iter()
                    .rev()
                    .map(|s| Op::RemoveSource { id: s.id.clone() }),
            );
            ops.extend(
                sources
                    .into_iter()
                    .enumerate()
                    .map(|(index, source)| Op::AddSource { index, source }),
            );
            ops.extend(
                scenes
                    .into_iter()
                    .enumerate()
                    .map(|(index, scene)| Op::AddScene { index, scene }),
            );
        }
        Mode::Merge => {
            // Only what's new, after what's there.
            ops.extend(
                sources
                    .into_iter()
                    .enumerate()
                    .skip(current.sources.len())
                    .map(|(index, source)| Op::AddSource { index, source }),
            );
            ops.extend(
                scenes
                    .into_iter()
                    .enumerate()
                    .skip(current.scenes.len())
                    .map(|(index, scene)| Op::AddScene { index, scene }),
            );
        }
    }
    plan.op = Some(Op::Batch { ops });
    plan
}

fn empty(mode: Mode) -> Plan {
    Plan {
        mode,
        unchanged: false,
        scenes: Changes::default(),
        sources: Changes::default(),
        renamed: Vec::new(),
        op: None,
    }
}

fn replace(
    current: &Config,
    imported: &Config,
    on_program: Option<&Id>,
) -> (Vec<Source>, Vec<Scene>, Plan) {
    let mut plan = empty(Mode::Replace);
    let new_scene = |id: &Id| imported.scene(id).is_some();
    let new_source = |id: &Id| imported.source(id).is_some();

    // What the rest of the config points at, and so stays.
    let mut roots: Vec<(Id, String)> = Vec::new();
    if let Some(id) = on_program {
        roots.push((id.clone(), "it's on program".into()));
    }
    if let Some(id) = &current.program_scene {
        roots.push((id.clone(), "it's the program scene at start".into()));
    }
    for p in &current.profiles {
        if let Some(id) = &p.program_scene {
            roots.push((id.clone(), format!("profile `{}` starts on it", p.id)));
        }
    }
    for t in &current.stream_types {
        if let Some(id) = &t.scene {
            roots.push((id.clone(), format!("stream type `{}` starts on it", t.id)));
        }
    }
    let mut kept_scenes: BTreeMap<Id, String> = BTreeMap::new();
    let mut kept_sources: BTreeMap<Id, String> = BTreeMap::new();
    let mut todo: Vec<(Id, String)> = roots;
    while let Some((id, why)) = todo.pop() {
        if new_scene(&id) || kept_scenes.contains_key(&id) {
            continue;
        }
        let Some(scene) = current.scene(&id) else {
            continue;
        };
        kept_scenes.insert(id.clone(), why);
        for item in &scene.items {
            if let Some(nested) = &item.scene {
                todo.push((nested.clone(), format!("kept scene `{id}` shows it")));
            }
            let uses = item
                .source
                .iter()
                .chain(item.fallback.as_ref().and_then(|f| f.source.as_ref()));
            for s in uses {
                keep_source(
                    current,
                    s,
                    format!("kept scene `{id}` uses it"),
                    &new_source,
                    &mut kept_sources,
                );
            }
        }
    }

    let mut sources: Vec<Source> = imported.sources.clone();
    sources.extend(
        current
            .sources
            .iter()
            .filter(|s| kept_sources.contains_key(&s.id))
            .cloned(),
    );
    let mut scenes: Vec<Scene> = imported.scenes.clone();
    scenes.extend(
        current
            .scenes
            .iter()
            .filter(|s| kept_scenes.contains_key(&s.id))
            .cloned(),
    );

    for s in &imported.sources {
        let c = &mut plan.sources;
        match current.source(&s.id) {
            None => c.add.push(s.id.clone()),
            Some(old) if old == s => c.same.push(s.id.clone()),
            Some(_) => c.replace.push(s.id.clone()),
        }
    }
    for s in &current.sources {
        if let Some(why) = kept_sources.remove(&s.id) {
            plan.sources.keep.push(Kept {
                id: s.id.clone(),
                why,
            });
        } else if !new_source(&s.id) {
            plan.sources.remove.push(s.id.clone());
        }
    }
    for s in &imported.scenes {
        let c = &mut plan.scenes;
        match current.scene(&s.id) {
            None => c.add.push(s.id.clone()),
            Some(old) if old == s => c.same.push(s.id.clone()),
            Some(_) => c.replace.push(s.id.clone()),
        }
    }
    for s in &current.scenes {
        if let Some(why) = kept_scenes.remove(&s.id) {
            plan.scenes.keep.push(Kept {
                id: s.id.clone(),
                why,
            });
        } else if !new_scene(&s.id) {
            plan.scenes.remove.push(s.id.clone());
        }
    }
    (sources, scenes, plan)
}

/// Keep source `id` of `current`, and the sources it falls back to.
fn keep_source(
    current: &Config,
    id: &Id,
    why: String,
    new_source: &dyn Fn(&Id) -> bool,
    kept: &mut BTreeMap<Id, String>,
) {
    let mut todo = vec![(id.clone(), why)];
    while let Some((id, why)) = todo.pop() {
        if new_source(&id) || kept.contains_key(&id) {
            continue;
        }
        let Some(source) = current.source(&id) else {
            continue;
        };
        kept.insert(id.clone(), why);
        if let Some(f) = source.fallback.as_ref().and_then(|f| f.source.as_ref()) {
            todo.push((f.clone(), format!("kept source `{id}` falls back to it")));
        }
    }
}

fn merge(current: &Config, imported: &Config) -> (Vec<Source>, Vec<Scene>, Plan) {
    let mut plan = empty(Mode::Merge);
    let mut sources = current.sources.clone();
    let mut source_ids: BTreeMap<Id, Id> = BTreeMap::new();
    // Fallback targets first, so a source compares with its fallback's final id.
    for i in order(&imported.sources, |s| {
        s.fallback.iter().filter_map(|f| f.source.clone()).collect()
    }) {
        let mut s = imported.sources[i].clone();
        if let Some(f) = s.fallback.as_mut().and_then(|f| f.source.as_mut()) {
            *f = source_ids.get(f).cloned().unwrap_or_else(|| f.clone());
        }
        let taken = |id: &Id| imported.source(id).is_some();
        let (id, name, fresh) = place(&s.id, &s.name, taken, |id, name| {
            let mut c = s.clone();
            c.id = id.clone();
            c.name = name.to_string();
            match sources.iter().find(|o| &o.id == id) {
                None => Some((true, c)),
                Some(o) if *o == c => Some((false, c)),
                Some(_) => None,
            }
        });
        let changes = &mut plan.sources;
        let (is_new, c) = fresh;
        if is_new {
            changes.add.push(id.clone());
            sources.push(c);
        } else {
            changes.same.push(id.clone());
        }
        if id != s.id {
            plan.renamed.push(Renamed {
                kind: "source",
                from: s.id.clone(),
                to: id.clone(),
                name,
            });
        }
        source_ids.insert(s.id, id);
    }

    let mut scenes = current.scenes.clone();
    let mut scene_ids: BTreeMap<Id, Id> = BTreeMap::new();
    // Nested scenes first, so a scene compares with its nested scenes' final ids.
    for i in order(&imported.scenes, |s| {
        s.items.iter().filter_map(|i| i.scene.clone()).collect()
    }) {
        let mut s = imported.scenes[i].clone();
        for item in &mut s.items {
            let renamed = |map: &BTreeMap<Id, Id>, id: &mut Id| {
                if let Some(to) = map.get(id) {
                    *id = to.clone();
                }
            };
            if let Some(id) = item.source.as_mut() {
                renamed(&source_ids, id);
            }
            if let Some(id) = item.fallback.as_mut().and_then(|f| f.source.as_mut()) {
                renamed(&source_ids, id);
            }
            if let Some(id) = item.scene.as_mut() {
                renamed(&scene_ids, id);
            }
        }
        let taken = |id: &Id| imported.scene(id).is_some();
        let (id, name, (is_new, c)) = place(&s.id, &s.name, taken, |id, name| {
            let mut c = s.clone();
            c.id = id.clone();
            c.name = name.to_string();
            match scenes.iter().find(|o| &o.id == id) {
                None => Some((true, c)),
                Some(o) if *o == c => Some((false, c)),
                Some(_) => None,
            }
        });
        if is_new {
            plan.scenes.add.push(id.clone());
            scenes.push(c);
        } else {
            plan.scenes.same.push(id.clone());
        }
        if id != s.id {
            plan.renamed.push(Renamed {
                kind: "scene",
                from: s.id.clone(),
                to: id.clone(),
                name,
            });
        }
        scene_ids.insert(s.id, id);
    }
    // The import's own order, not the order they were placed in.
    let src_rank: BTreeMap<Id, usize> = imported
        .sources
        .iter()
        .enumerate()
        .map(|(i, s)| (source_ids[&s.id].clone(), i))
        .collect();
    sources[current.sources.len()..].sort_by_key(|s| src_rank[&s.id]);
    let scene_rank: BTreeMap<Id, usize> = imported
        .scenes
        .iter()
        .enumerate()
        .map(|(i, s)| (scene_ids[&s.id].clone(), i))
        .collect();
    scenes[current.scenes.len()..].sort_by_key(|s| scene_rank[&s.id]);
    plan.sources.add.sort_by_key(|id| src_rank[id]);
    plan.sources.same.sort_by_key(|id| src_rank[id]);
    plan.scenes.add.sort_by_key(|id| scene_rank[id]);
    plan.scenes.same.sort_by_key(|id| scene_rank[id]);
    plan.renamed.sort_by_key(|r| {
        let rank = if r.kind == "source" {
            &src_rank
        } else {
            &scene_rank
        };
        (r.kind == "scene", rank[&r.to])
    });
    (sources, scenes, plan)
}

/// The first of `id`, `id-2`, `id-3`, … that `fits` takes (it says whether that slot is free
/// or already holds the same thing), skipping suffixed ids the import itself uses.
fn place<T>(
    id: &Id,
    name: &str,
    imported_has: impl Fn(&Id) -> bool,
    mut fits: impl FnMut(&Id, &str) -> Option<T>,
) -> (Id, String, T) {
    for n in 1.. {
        let (cand, cand_name) = if n == 1 {
            (id.clone(), name.to_string())
        } else {
            (Id::new(format!("{id}-{n}")), format!("{name} ({n})"))
        };
        if n > 1 && imported_has(&cand) {
            continue;
        }
        if let Some(t) = fits(&cand, &cand_name) {
            return (cand, cand_name, t);
        }
    }
    unreachable!("some suffix is always free")
}

/// Indices of `items` with each one's dependencies (ids among `items`) before it. A loop,
/// which wouldn't validate anyway, falls back to the given order.
fn order<T: HasId>(items: &[T], deps: impl Fn(&T) -> Vec<Id>) -> Vec<usize> {
    let index: BTreeMap<&Id, usize> = items.iter().enumerate().map(|(i, t)| (t.id(), i)).collect();
    let mut done = BTreeSet::new();
    let mut out = Vec::with_capacity(items.len());
    fn visit<T: HasId>(
        i: usize,
        items: &[T],
        index: &BTreeMap<&Id, usize>,
        deps: &dyn Fn(&T) -> Vec<Id>,
        done: &mut BTreeSet<usize>,
        out: &mut Vec<usize>,
        depth: usize,
    ) {
        if done.contains(&i) || depth > items.len() {
            return;
        }
        done.insert(i);
        for d in deps(&items[i]) {
            if let Some(&j) = index.get(&d) {
                visit(j, items, index, deps, done, out, depth + 1);
            }
        }
        out.push(i);
    }
    for i in 0..items.len() {
        visit(i, items, &index, &deps, &mut done, &mut out, 0);
    }
    out
}

trait HasId {
    fn id(&self) -> &Id;
}
impl HasId for Source {
    fn id(&self) -> &Id {
        &self.id
    }
}
impl HasId for Scene {
    fn id(&self) -> &Id {
        &self.id
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{SceneItem, SourceKind};

    fn source(id: &str, color: &str) -> Source {
        Config::from_toml(&format!(
            "schema_version = 1\n[[source]]\nid = \"{id}\"\nname = \"{id}\"\nkind = \"color\"\ncolor = \"{color}\"\n"
        ))
        .unwrap()
        .sources
        .remove(0)
    }

    fn scene(id: &str, name: &str, shows: &[&str]) -> Scene {
        Scene {
            id: Id::new(id),
            name: name.into(),
            items: shows
                .iter()
                .map(|s| toml::from_str::<SceneItem>(&format!("source = \"{s}\"")).unwrap())
                .collect(),
            profiles: vec![],
            transition: None,
            switch: vec![],
            extra: Default::default(),
        }
    }

    fn config(sources: Vec<Source>, scenes: Vec<Scene>) -> Config {
        let mut c = Config::new();
        c.sources = sources;
        c.scenes = scenes;
        c
    }

    fn apply(c: &Config, p: &Plan) -> Config {
        let mut c = c.clone();
        if let Some(op) = p.op.clone() {
            op.apply(&mut c).unwrap();
        }
        c
    }

    #[test]
    fn merge_suffixes_what_differs_and_reuses_what_matches() {
        let current = config(
            vec![source("cam", "#000000"), source("logo", "#ffffff")],
            vec![scene("main", "Main", &["cam"])],
        );
        let imported = config(
            vec![source("cam", "#ff0000"), source("logo", "#ffffff")],
            vec![scene("main", "Main", &["cam", "logo"])],
        );
        let p = plan(&current, &imported, Mode::Merge, None);
        assert_eq!(p.sources.add, [Id::new("cam-2")]);
        assert_eq!(p.sources.same, [Id::new("logo")]);
        assert_eq!(p.scenes.add, [Id::new("main-2")]);
        let after = apply(&current, &p);
        let main2 = after.scene(&Id::new("main-2")).unwrap();
        assert_eq!(main2.name, "Main (2)");
        assert_eq!(main2.items[0].source, Some(Id::new("cam-2")));
        assert_eq!(main2.items[1].source, Some(Id::new("logo")));
        assert_eq!(after.source(&Id::new("cam-2")).unwrap().name, "cam (2)");
        let again = plan(&after, &imported, Mode::Merge, None);
        assert!(again.unchanged, "{again:#?}");
        assert!(again.op.is_none());
        assert_eq!(again.scenes.same, [Id::new("main-2")]);
    }

    #[test]
    fn replace_keeps_what_the_config_still_points_at() {
        let mut current = config(
            vec![source("cam", "#000000"), source("old", "#111111")],
            vec![
                scene("start", "Start", &["old"]),
                scene("gone", "Gone", &["old"]),
                scene("live", "Live", &["cam"]),
            ],
        );
        current.program_scene = Some(Id::new("start"));
        let imported = config(
            vec![source("cam", "#ff0000")],
            vec![scene("main", "Main", &["cam"])],
        );
        let p = plan(&current, &imported, Mode::Replace, Some(&Id::new("live")));
        assert_eq!(p.scenes.remove, [Id::new("gone")]);
        let kept: Vec<_> = p.scenes.keep.iter().map(|k| k.id.as_str()).collect();
        assert_eq!(kept, ["start", "live"]);
        assert_eq!(p.sources.replace, [Id::new("cam")]);
        assert_eq!(p.sources.keep[0].id, Id::new("old"));
        let after = apply(&current, &p);
        let ids: Vec<_> = after.scenes.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["main", "start", "live"]);
        assert!(matches!(
            after.source(&Id::new("cam")).unwrap().kind,
            SourceKind::Color { .. }
        ));
        let again = plan(&after, &imported, Mode::Replace, Some(&Id::new("live")));
        assert!(again.unchanged, "{again:#?}");
    }
}
