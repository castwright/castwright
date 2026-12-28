// SPDX-License-Identifier: AGPL-3.0-or-later
use castwright_core::Config;
use castwright_core::edit::{ChangeKind, Document, EditError, ItemPatch, Op};
use castwright_core::model::{Crop, Filter, Id, SceneItem, Transform};
use pretty_assertions::assert_eq;
use proptest::prelude::*;

const BENCH: &str = include_str!("fixtures/bench.toml");

fn bench() -> Config {
    Config::from_toml(BENCH).unwrap()
}

fn id(s: &str) -> Id {
    Id::new(s)
}

fn first_scene_with_items(c: &Config) -> (Id, usize) {
    let s = c.scenes.iter().find(|s| s.items.len() >= 2).unwrap();
    (s.id.clone(), s.items.len())
}

fn transform(x: f32) -> Transform {
    toml::from_str(&format!("x = {x}\ny = 10\nwidth = 640\nheight = 360")).unwrap()
}

#[test]
fn a_patch_changes_only_its_fields_and_its_inverse_restores_them() {
    let mut c = bench();
    let before = c.clone();
    let (scene, _) = first_scene_with_items(&c);
    let op = Op::SetItem {
        scene: scene.clone(),
        index: 0,
        patch: ItemPatch {
            transform: Some(Some(transform(100.0))),
            crop: Some(Crop {
                left: 8,
                ..Crop::default()
            }),
            alpha: Some(0.5),
            ..ItemPatch::default()
        },
    };
    let inverse = op.apply(&mut c).unwrap();
    let item = &c.scene(&scene).unwrap().items[0];
    assert_eq!(item.transform, Some(transform(100.0)));
    assert_eq!(item.crop.left, 8);
    assert_eq!(item.alpha, 0.5);
    let old = &before.scene(&scene).unwrap().items[0];
    assert_eq!(item.visible, old.visible);
    assert_eq!(item.filters, old.filters);

    inverse.apply(&mut c).unwrap();
    assert_eq!(c, before);
}

#[test]
fn an_item_takes_a_label_and_a_lock_and_null_clears_the_label() {
    let mut c = bench();
    let before = c.clone();
    let (scene, _) = first_scene_with_items(&c);
    let op: Op = serde_json::from_value(serde_json::json!({
        "op": "set-item", "scene": scene.0, "index": 0, "name": "Scope (wide)", "locked": true,
    }))
    .unwrap();
    let inverse = op.apply(&mut c).unwrap();
    let item = &c.scene(&scene).unwrap().items[0];
    assert_eq!(item.name.as_deref(), Some("Scope (wide)"));
    assert!(item.locked);
    // Both survive a trip through the file.
    let back = Config::from_toml(&c.to_toml().unwrap()).unwrap();
    assert_eq!(back.scene(&scene).unwrap().items[0], *item);

    let clear: Op = serde_json::from_value(serde_json::json!({
        "op": "set-item", "scene": scene.0, "index": 0, "name": null,
    }))
    .unwrap();
    let undo_clear = clear.apply(&mut c).unwrap();
    assert_eq!(c.scene(&scene).unwrap().items[0].name, None);
    assert!(c.scene(&scene).unwrap().items[0].locked);
    undo_clear.apply(&mut c).unwrap();
    inverse.apply(&mut c).unwrap();
    assert_eq!(c, before);
}

#[test]
fn an_op_that_breaks_the_config_is_refused_and_changes_nothing() {
    let mut c = bench();
    let before = c.clone();
    // The Mevo is on screen in several scenes.
    match (Op::RemoveSource { id: id("mevo") }).apply(&mut c) {
        Err(EditError::Invalid(p)) => assert!(!p.is_empty()),
        other => panic!("expected a refusal, got {other:?}"),
    }
    let (scene, len) = first_scene_with_items(&c);
    let bad = [
        Op::SetItem {
            scene: scene.clone(),
            index: 0,
            patch: ItemPatch {
                alpha: Some(2.0),
                ..ItemPatch::default()
            },
        },
        Op::SetItem {
            scene: scene.clone(),
            index: len,
            patch: ItemPatch::default(),
        },
        Op::MoveItem {
            scene: scene.clone(),
            from: 0,
            to: len,
        },
        Op::RenameScene {
            id: id("no-such-scene"),
            name: "x".into(),
        },
        Op::DuplicateScene {
            id: scene.clone(),
            new_id: c.scenes[0].id.clone(),
            name: "dup".into(),
        },
    ];
    for op in bad {
        assert!(op.clone().apply(&mut c).is_err(), "{op:?} applied");
    }
    assert_eq!(c, before);
}

#[test]
fn a_scene_in_use_as_a_nested_item_or_program_cant_be_removed() {
    let mut c = bench();
    let target = c.scenes[0].id.clone();
    c.program_scene = Some(target.clone());
    assert!((Op::RemoveScene { id: target }).apply(&mut c).is_err());
}

#[test]
fn ops_read_as_json_with_a_null_transform_clearing_it() {
    let op: Op = serde_json::from_value(serde_json::json!({
        "op": "set-item", "scene": "s", "index": 2, "transform": null, "visible": false
    }))
    .unwrap();
    assert_eq!(
        op,
        Op::SetItem {
            scene: id("s"),
            index: 2,
            patch: ItemPatch {
                transform: Some(None),
                visible: Some(false),
                ..ItemPatch::default()
            }
        }
    );
    let op: Op = serde_json::from_value(serde_json::json!({
        "op": "set-item", "scene": "s", "index": 2, "alpha": 0.25
    }))
    .unwrap();
    let Op::SetItem { patch, .. } = &op else {
        unreachable!()
    };
    assert_eq!(patch.transform, None);
    let back: Op = serde_json::from_value(serde_json::to_value(&op).unwrap()).unwrap();
    assert_eq!(back, op);
}

#[test]
fn a_document_saves_each_change_keeps_a_backup_and_leaves_relative_paths_alone() {
    let dir = std::env::temp_dir().join(format!("cw-edit-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("bench.toml");
    let text = BENCH.to_string()
        + "\n[[source]]\nid = \"slate\"\nname = \"Slate\"\nkind = \"image\"\npath = \"art/slate.png\"\n";
    std::fs::write(&path, &text).unwrap();

    let mut doc = Document::open(&path).unwrap();
    let (scene, _) = first_scene_with_items(doc.config());
    let change = doc
        .apply(Op::RenameScene {
            id: scene.clone(),
            name: "Renamed".into(),
        })
        .unwrap();
    assert_eq!(
        (change.seq, change.kind, change.save_error),
        (1, ChangeKind::Edit, None)
    );

    let saved = Config::from_toml(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved.scene(&scene).unwrap().name, "Renamed");
    assert_eq!(
        std::fs::read_to_string(dir.join("bench.toml.bak")).unwrap(),
        text
    );
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("path = \"art/slate.png\"")
    );
    assert!(!dir.join("bench.toml.tmp").exists());

    let resolved = doc.resolved();
    let slate = resolved.source(&id("slate")).unwrap();
    assert_eq!(
        slate.kind,
        castwright_core::model::SourceKind::Image {
            path: dir.join("art/slate.png")
        }
    );

    let undo = doc.undo().unwrap();
    assert_eq!((undo.seq, undo.kind), (2, ChangeKind::Undo));
    let saved = Config::from_toml(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_ne!(saved.scene(&scene).unwrap().name, "Renamed");
    assert!(matches!(doc.undo(), Err(EditError::Empty(_))));
    assert_eq!(doc.redo().unwrap().kind, ChangeKind::Redo);
    assert_eq!(doc.config().scene(&scene).unwrap().name, "Renamed");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_new_edit_clears_redo() {
    let mut doc = Document::unsaved(bench());
    let scene = doc.config().scenes[0].id.clone();
    let rename = |n: &str| Op::RenameScene {
        id: scene.clone(),
        name: n.into(),
    };
    doc.apply(rename("a")).unwrap();
    doc.undo().unwrap();
    assert!(doc.can_redo());
    doc.apply(rename("b")).unwrap();
    assert!(!doc.can_redo());
}

/// Build a valid-looking op for the config's current state from random numbers. Some still
/// fail (validation), which the properties below must survive too.
fn op_for(c: &Config, kind: u8, a: usize, b: usize, x: f32) -> Op {
    let scene = &c.scenes[a % c.scenes.len()];
    let n = scene.items.len().max(1);
    let item = |i: usize| i % n;
    let sid = scene.id.clone();
    match kind % 11 {
        10 => Op::Batch {
            ops: vec![
                op_for(c, (a % 10) as u8, b, a, x),
                op_for(c, (b % 10) as u8, a, b, x / 2.0),
            ],
        },
        0 => Op::SetItem {
            scene: sid,
            index: item(b),
            patch: ItemPatch {
                transform: Some(if b.is_multiple_of(3) {
                    None
                } else {
                    Some(transform(x))
                }),
                rotation: Some([0, 90, 180, 270][b % 4]),
                name: Some(b.is_multiple_of(2).then(|| format!("label {a}"))),
                locked: Some(a.is_multiple_of(2)),
                ..ItemPatch::default()
            },
        },
        1 => Op::SetItem {
            scene: sid,
            index: item(b),
            patch: ItemPatch {
                alpha: Some((x / 1000.0).clamp(0.0, 1.0)),
                visible: Some(b.is_multiple_of(2)),
                filters: Some(if b.is_multiple_of(2) {
                    vec![]
                } else {
                    vec![Filter::Sharpen { amount: 0.2 }]
                }),
                filters_off: Some(if b.is_multiple_of(3) {
                    vec![Filter::Sharpen { amount: 0.5 }]
                } else {
                    vec![]
                }),
                ..ItemPatch::default()
            },
        },
        2 => Op::MoveItem {
            scene: sid,
            from: item(a),
            to: item(b),
        },
        3 => Op::AddItem {
            scene: sid,
            index: b % (scene.items.len() + 1),
            item: SceneItem {
                fallback: None,
                source: Some(c.sources[b % c.sources.len()].id.clone()),
                scene: None,
                transform: Some(transform(x)),
                crop: Crop::default(),
                rotation: 0,
                alpha: 1.0,
                visible: true,
                filters: vec![],
                filters_off: Vec::new(),
                locked: b.is_multiple_of(2),
                name: b.is_multiple_of(3).then(|| format!("layer {b}")),
                extra: toml::Table::new(),
            },
        },
        4 => Op::RemoveItem {
            scene: sid,
            index: item(b),
        },
        5 => Op::RenameScene {
            id: sid,
            name: format!("Scene {b}"),
        },
        6 => Op::DuplicateScene {
            id: sid,
            new_id: id(&format!("copy-{a}-{b}")),
            name: "Copy".into(),
        },
        7 => Op::RemoveScene { id: sid },
        8 => Op::RemoveSource {
            id: c.sources[b % c.sources.len()].id.clone(),
        },
        _ => {
            let mut source = c.sources[b % c.sources.len()].clone();
            source.name = format!("Source {a}");
            source.volume = (x / 1000.0).clamp(0.0, 2.0) as f64;
            Op::SetSource { source }
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Every op either applies and its inverse puts the config back exactly, or is refused
    /// and leaves it untouched.
    #[test]
    fn each_op_and_its_inverse_round_trip(
        steps in prop::collection::vec((any::<u8>(), any::<usize>(), any::<usize>(), 0f32..1000.0), 1..40)
    ) {
        let mut c = bench();
        for (kind, a, b, x) in steps {
            if c.scenes.is_empty() || c.sources.is_empty() {
                break;
            }
            let before = c.clone();
            let op = op_for(&c, kind, a, b, x);
            match op.apply(&mut c) {
                Ok(inverse) => {
                    prop_assert!(c.validate().is_empty());
                    let mut back = c.clone();
                    inverse.apply(&mut back).unwrap();
                    prop_assert_eq!(&back, &before);
                }
                Err(_) => prop_assert_eq!(&c, &before),
            }
        }
    }

    /// Undoing every edit returns the starting config; redoing them all returns the end.
    #[test]
    fn undo_all_then_redo_all(
        steps in prop::collection::vec((any::<u8>(), any::<usize>(), any::<usize>(), 0f32..1000.0), 1..40)
    ) {
        let start = bench();
        let mut doc = Document::unsaved(start.clone());
        let mut done = 0;
        for (kind, a, b, x) in steps {
            let c = doc.config();
            if c.scenes.is_empty() || c.sources.is_empty() {
                break;
            }
            let op = op_for(c, kind, a, b, x);
            if doc.apply(op).is_ok() {
                done += 1;
            }
        }
        let end = doc.config().clone();
        for _ in 0..done {
            doc.undo().unwrap();
        }
        prop_assert_eq!(doc.config(), &start);
        prop_assert!(!doc.can_undo());
        for _ in 0..done {
            doc.redo().unwrap();
        }
        prop_assert_eq!(doc.config(), &end);
        prop_assert_eq!(doc.seq(), 3 * done as u64);
    }
}

#[test]
fn a_change_the_engine_refuses_is_neither_kept_nor_saved() {
    let mut doc = Document::unsaved(bench());
    let before = doc.config().clone();
    let scene = before.scenes[0].id.clone();
    let rename = Op::RenameScene {
        id: scene.clone(),
        name: "x".into(),
    };
    let err = doc
        .apply_with(rename.clone(), |next| {
            assert_eq!(next.scene(&scene).unwrap().name, "x");
            Err("busy".into())
        })
        .unwrap_err();
    assert!(matches!(err, EditError::Refused(m) if m == "busy"));
    assert_eq!(
        (doc.config(), doc.seq(), doc.can_undo()),
        (&before, 0, false)
    );

    doc.apply(rename).unwrap();
    assert!(doc.undo_with(|_| Err("no".into())).is_err());
    assert!(doc.can_undo() && !doc.can_redo());
    doc.undo().unwrap();
    assert!(doc.redo_with(|_| Err("no".into())).is_err());
    assert!(doc.can_redo() && !doc.can_undo());
    assert_eq!(doc.config(), &before);
}

#[test]
fn a_batch_applies_all_or_nothing_and_undoes_as_one() {
    let mut doc = Document::unsaved(bench());
    let before = doc.config().clone();
    let scene = before.scenes[0].id.clone();
    let rename = |n: &str| Op::RenameScene {
        id: scene.clone(),
        name: n.into(),
    };
    let bad = Op::Batch {
        ops: vec![rename("a"), Op::RemoveScene { id: id("nope") }],
    };
    assert!(doc.apply(bad).is_err());
    assert_eq!(doc.config(), &before);

    doc.apply(Op::Batch {
        ops: vec![rename("a"), rename("b")],
    })
    .unwrap();
    assert_eq!(doc.config().scene(&scene).unwrap().name, "b");
    let undo = doc.undo().unwrap();
    assert!(matches!(undo.op, Op::Batch { ref ops } if ops.len() == 2));
    assert_eq!(doc.config(), &before);
}

/// The fixture with a comment on every source and a trailing one on the canvas width, as a
/// hand-kept config would have.
fn commented() -> String {
    BENCH
        .replacen("width = 1920\n", "width = 1920 # full HD\n", 1)
        .replace(
            "[[source]]\nid = ",
            "[[source]]\n# one of the bench's inputs\nid = ",
        )
}

/// Each `[[source]]` block of `text`, by id.
fn source_blocks(text: &str) -> Vec<(String, String)> {
    text.split("\n[[")
        .filter(|b| b.starts_with("source]]"))
        .filter_map(|b| {
            let id = b.split("id = \"").nth(1)?.split('"').next()?.to_string();
            let block = b.split("\n\n").next()?.to_string();
            Some((id, block))
        })
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    /// Saving after any edits keeps the file's comments, leaves every source the edits didn't
    /// touch exactly as written, and reads back as the edited config.
    #[test]
    fn saves_keep_comments_and_untouched_text(
        steps in prop::collection::vec((any::<u8>(), any::<usize>(), any::<usize>(), 0f32..1000.0), 1..12)
    ) {
        let text = commented();
        let start = Config::from_toml(&text).unwrap();
        let mut c = start.clone();
        for (kind, a, b, x) in steps {
            if c.scenes.is_empty() || c.sources.is_empty() {
                break;
            }
            let op = op_for(&c, kind, a, b, x);
            let _ = op.apply(&mut c);
        }
        let merged = castwright_core::keep_layout::merge(&text, &c.to_toml().unwrap(), |t| {
            Config::from_toml(t).is_ok_and(|r| r == c)
        });
        prop_assert!(merged.is_some(), "the merge fell back to a plain save");
        let merged = merged.unwrap();
        prop_assert!(merged.starts_with("# A BENCH repair-stream config"));
        prop_assert!(merged.contains("width = 1920 # full HD\n"));
        prop_assert_eq!(Config::from_toml(&merged).unwrap(), c.clone());
        for (id, block) in source_blocks(&text) {
            let id = Id::new(id);
            if c.source(&id).is_some() && c.source(&id) == start.source(&id) {
                prop_assert!(merged.contains(&block), "{} changed:\n{}", id, merged);
            }
        }
    }
}

#[test]
fn a_document_save_keeps_the_files_comments() {
    let dir = std::env::temp_dir().join(format!("cw-edit-keep-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("bench.toml");
    std::fs::write(&path, commented()).unwrap();
    let mut doc = Document::open(&path).unwrap();
    let (scene, _) = first_scene_with_items(doc.config());
    doc.apply(Op::RenameScene {
        id: scene.clone(),
        name: "Renamed".into(),
    })
    .unwrap();
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(
        saved.starts_with("# A BENCH repair-stream config"),
        "{saved}"
    );
    assert!(saved.contains("width = 1920 # full HD\n"));
    assert!(saved.contains("name = \"Renamed\""));
    // Only the renamed line differs.
    let before = commented();
    let changed: Vec<_> = before
        .lines()
        .zip(saved.lines())
        .filter(|(a, b)| a != b)
        .collect();
    assert_eq!(changed.len(), 1, "{changed:?}");
    assert_eq!(before.lines().count(), saved.lines().count());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn event_rules_are_an_edit_saved_checked_and_undone() {
    use castwright_core::event_actions::ActionRule;
    let dir = std::env::temp_dir().join(format!("cw-edit-rules-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("bench.toml");
    std::fs::write(&path, commented()).unwrap();
    let mut doc = Document::open(&path).unwrap();
    let rule = ActionRule {
        id: Some("sub-boom".into()),
        enabled: true,
        kind: "sub".into(),
        tier: Some("3".into()),
        plugin: "spritewright".into(),
        action: "emotes.explode".into(),
        params: Some(serde_json::json!({ "count": "{count}", "size": 1.5 })),
        ..Default::default()
    };
    let op = Op::SetEventActions {
        rules: vec![rule.clone()],
    };
    assert!(op.admin_only());
    assert!(
        Op::Batch {
            ops: vec![op.clone()]
        }
        .admin_only()
    );
    doc.apply(op).unwrap();
    assert_eq!(doc.config().alerts.actions, vec![rule.clone()]);
    // Saved, comments kept, and it reads back the same.
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(saved.starts_with("# A BENCH repair-stream config"));
    assert!(saved.contains("[[alerts.actions]]"), "{saved}");
    let reread = Config::from_toml(&saved).unwrap();
    assert_eq!(reread.alerts.actions, vec![rule]);

    // A bad rule is refused by the same checks loading uses, and nothing changes.
    let bad = ActionRule {
        kind: "subb".into(),
        plugin: "p".into(),
        action: "a".into(),
        ..Default::default()
    };
    let err = doc
        .apply(Op::SetEventActions { rules: vec![bad] })
        .unwrap_err();
    assert!(matches!(err, EditError::Invalid(_)), "{err}");
    assert!(
        err.to_string().contains("isn't a stream event kind"),
        "{err}"
    );
    assert_eq!(doc.config().alerts.actions.len(), 1);

    let undo = doc.undo().unwrap();
    assert_eq!(undo.kind, ChangeKind::Undo);
    assert!(doc.config().alerts.actions.is_empty());
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(!saved.contains("[[alerts.actions]]"), "{saved}");
    assert!(
        !Op::RenameScene {
            id: id("x"),
            name: "y".into()
        }
        .admin_only()
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_guest_send_is_added_saved_and_taken_out_again() {
    let dir = std::env::temp_dir().join(format!("cw-edit-guest-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("show.toml");
    std::fs::write(&path, format!("# my bench\n{BENCH}")).unwrap();
    let mut doc = Document::open(&path).unwrap();
    let before = doc.config().clone();
    assert!(before.audio.guest.is_none());
    let strip = before.sources[0].id.clone();

    let add = |strip: &str| -> Op {
        serde_json::from_value(serde_json::json!({
            "op": "add-guest", "guest": {"sends": {strip: "post"}},
        }))
        .unwrap()
    };
    assert!(!add("mic").admin_only());
    // A strip that isn't there is refused, and nothing changes.
    let err = doc.apply(add("ghost")).unwrap_err().to_string();
    assert!(err.contains("there's no source `ghost`"), "{err}");
    assert_eq!(doc.config(), &before);

    doc.apply(add(strip.as_str())).unwrap();
    let saved = Config::load(&path).unwrap().audio.guest.unwrap();
    assert_eq!((saved.volume, saved.mute), (1.0, false));
    assert_eq!(saved.sends.keys().collect::<Vec<_>>(), [&strip]);
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("# my bench")
    );
    // One at a time: a second would throw away the strips the first has.
    let err = doc.apply(add(strip.as_str())).unwrap_err().to_string();
    assert_eq!(err, "there's a guest send already");

    doc.undo().unwrap();
    assert_eq!(Config::load(&path).unwrap().audio.guest, None);
    doc.redo().unwrap();
    assert_eq!(doc.config().audio.guest.as_ref(), Some(&saved));
    doc.apply(serde_json::from_value(serde_json::json!({"op": "remove-guest"})).unwrap())
        .unwrap();
    assert_eq!(doc.config(), &before);
    let err = doc.apply(Op::RemoveGuest).unwrap_err().to_string();
    assert_eq!(err, "no guest send");
    std::fs::remove_dir_all(&dir).unwrap();
}
