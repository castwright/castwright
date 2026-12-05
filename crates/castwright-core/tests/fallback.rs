// SPDX-License-Identifier: AGPL-3.0-or-later
//! Fallback slates (§2.19): the config side.
use std::path::Path;

use castwright_core::edit::{ItemPatch, Op};
use castwright_core::model::{Fallback, FallbackTarget, Id};
use castwright_core::{Config, Problem};
use pretty_assertions::assert_eq;

fn id(s: &str) -> Id {
    Id::new(s)
}

/// Two cameras and a colour, one scene showing the camera with `item` as its extra keys, and
/// `cam_extra` / `cam2_extra` added to the cameras' tables.
fn config(item: &str, cam_extra: &str, cam2_extra: &str) -> String {
    format!(
        r##"schema_version = 1

[[source]]
id = "cam"
name = "Camera"
kind = "test-pattern"
{cam_extra}

[[source]]
id = "cam2"
name = "Overhead"
kind = "test-pattern"
{cam2_extra}

[[scene]]
id = "main"
name = "Main"
  [[scene.items]]
  source = "cam"
  {item}
"##
    )
}

fn problems(text: &str) -> Vec<Problem> {
    match Config::from_toml(text) {
        Ok(_) => vec![],
        Err(castwright_core::ConfigError::Invalid(p)) => p,
        Err(e) => panic!("{e}"),
    }
}

#[test]
fn an_item_fallback_reads_with_default_timing_and_round_trips() {
    let c = Config::from_toml(&config(
        r#"fallback = { image = "slates/brb.png" }"#,
        "",
        "",
    ))
    .unwrap();
    let f = c.scenes[0].items[0].fallback.as_ref().unwrap();
    assert_eq!(f, &Fallback::image("slates/brb.png"));
    assert_eq!((f.grace, f.fade), (2.0, 0.5));
    assert_eq!(
        f.target(),
        Some(FallbackTarget::Image(Path::new("slates/brb.png")))
    );
    assert!(c.scenes[0].items[0].extra.is_empty());
    let again = Config::from_toml(&c.to_toml().unwrap()).unwrap();
    assert_eq!(again, c);
    // Defaults aren't written out.
    assert!(!c.to_toml().unwrap().contains("grace"));
}

#[test]
fn a_source_fallback_stays_out_of_extra_and_round_trips() {
    let c = Config::from_toml(&config(
        "",
        "fallback = { color = \"#202020\", grace = 1.0, fade = 0.0 }",
        "",
    ))
    .unwrap();
    let cam = c.source(&id("cam")).unwrap();
    let f = cam.fallback.as_ref().unwrap();
    assert_eq!(f.target(), Some(FallbackTarget::Color("#202020")));
    assert_eq!((f.grace, f.fade), (1.0, 0.0));
    assert!(cam.extra.is_empty(), "{:?}", cam.extra);
    assert_eq!(Config::from_toml(&c.to_toml().unwrap()).unwrap(), c);
}

#[test]
fn a_fallback_names_exactly_one_thing() {
    assert_eq!(
        problems(&config("fallback = { grace = 1.0 }", "", "")),
        vec![Problem::FallbackTarget {
            owner: "scene `main` item 0".into()
        }]
    );
    assert_eq!(
        problems(&config(
            "",
            r##"fallback = { image = "a.png", color = "#000000" }"##,
            ""
        )),
        vec![Problem::FallbackTarget {
            owner: "source `cam`".into()
        }]
    );
}

#[test]
fn unknown_sources_bad_colours_and_bad_timing_are_reported() {
    assert_eq!(
        problems(&config(r#"fallback = { source = "ghost" }"#, "", "")),
        vec![Problem::UnknownFallbackSource {
            owner: "scene `main` item 0".into(),
            source: id("ghost"),
        }]
    );
    assert_eq!(
        problems(&config("", r#"fallback = { color = "grey" }"#, "")),
        vec![Problem::FallbackBadColor {
            owner: "source `cam`".into(),
            color: "grey".into(),
        }]
    );
    for timing in ["grace = -1.0", "fade = 600.0", "grace = nan"] {
        assert_eq!(
            problems(&config(
                &format!(r##"fallback = {{ color = "#000000", {timing} }}"##),
                "",
                ""
            )),
            vec![Problem::FallbackTiming {
                owner: "scene `main` item 0".into()
            }],
            "{timing}"
        );
    }
}

#[test]
fn sources_falling_back_to_each_other_in_a_loop_are_reported_once() {
    let p = problems(&config(
        "",
        r#"fallback = { source = "cam2" }"#,
        r#"fallback = { source = "cam" }"#,
    ));
    assert_eq!(
        p,
        vec![Problem::FallbackCycle {
            path: vec![id("cam"), id("cam2"), id("cam")]
        }]
    );
    assert_eq!(
        p[0].to_string(),
        "sources fall back to each other in a loop: cam → cam2 → cam"
    );
}

#[test]
fn an_item_falling_back_to_its_own_source_is_a_loop() {
    assert_eq!(
        problems(&config(r#"fallback = { source = "cam" }"#, "", "")),
        vec![Problem::FallbackCycle {
            path: vec![id("cam"), id("cam")]
        }]
    );
    // …and so is one whose fallback source falls back to the item's source.
    assert_eq!(
        problems(&config(
            r#"fallback = { source = "cam2" }"#,
            "",
            r#"fallback = { source = "cam" }"#
        )),
        vec![Problem::FallbackCycle {
            path: vec![id("cam"), id("cam2"), id("cam")]
        }]
    );
}

#[test]
fn a_nested_scene_item_cant_have_a_fallback() {
    let text = format!(
        "{}\n[[scene]]\nid = \"outer\"\nname = \"Outer\"\n  [[scene.items]]\n  scene = \"main\"\n  fallback = {{ color = \"#000000\" }}\n",
        config("", "", "")
    );
    assert_eq!(
        problems(&text),
        vec![Problem::FallbackOnScene {
            scene: id("outer"),
            index: 0
        }]
    );
}

fn targets(chain: Vec<&Fallback>) -> Vec<FallbackTarget<'_>> {
    chain.into_iter().filter_map(Fallback::target).collect()
}

#[test]
fn the_chain_is_the_items_fallback_then_each_fallback_sources_own() {
    let c = Config::from_toml(&config(
        r#"fallback = { source = "cam2", grace = 1.0 }"#,
        r##"fallback = { color = "#ff0000" }"##,
        r#"fallback = { image = "overhead-down.png" }"#,
    ))
    .unwrap();
    let item = c.scenes[0].items[0].fallback.as_ref();
    assert_eq!(
        targets(c.fallback_chain(&id("cam"), item)),
        vec![
            FallbackTarget::Source(&id("cam2")),
            FallbackTarget::Image(Path::new("overhead-down.png")),
        ]
    );
    // Without the item's own, the source's applies.
    assert_eq!(
        targets(c.fallback_chain(&id("cam"), None)),
        vec![FallbackTarget::Color("#ff0000")]
    );
    assert!(c.fallback_chain(&id("nope"), None).is_empty());
}

#[test]
fn slate_paths_resolve_against_the_config_folder() {
    let mut c = Config::from_toml(&config(
        r#"fallback = { image = "brb.png" }"#,
        r#"fallback = { image = "/abs/down.png" }"#,
        "",
    ))
    .unwrap();
    c.resolve_paths(Path::new("/shows/bench"));
    assert_eq!(
        c.scenes[0].items[0]
            .fallback
            .as_ref()
            .unwrap()
            .image
            .as_deref(),
        Some(Path::new("/shows/bench/brb.png"))
    );
    assert_eq!(
        c.source(&id("cam"))
            .unwrap()
            .fallback
            .as_ref()
            .unwrap()
            .image
            .as_deref(),
        Some(Path::new("/abs/down.png"))
    );
}

#[test]
fn set_item_sets_and_clears_a_fallback_and_undoes() {
    let mut c = Config::from_toml(&config("", "", "")).unwrap();
    let before = c.clone();
    let op: Op = serde_json::from_value(serde_json::json!({
        "op": "set-item", "scene": "main", "index": 0,
        "fallback": { "color": "#000000", "grace": 3.0 }
    }))
    .unwrap();
    let undo = op.apply(&mut c).unwrap();
    let f = c.scenes[0].items[0].fallback.as_ref().unwrap();
    assert_eq!(
        (f.target(), f.grace),
        (Some(FallbackTarget::Color("#000000")), 3.0)
    );
    assert_eq!(
        undo,
        Op::SetItem {
            scene: id("main"),
            index: 0,
            patch: ItemPatch {
                fallback: Some(None),
                ..Default::default()
            }
        }
    );
    // `null` clears it.
    let clear: Op = serde_json::from_value(serde_json::json!({
        "op": "set-item", "scene": "main", "index": 0, "fallback": null
    }))
    .unwrap();
    let mut cleared = c.clone();
    clear.apply(&mut cleared).unwrap();
    assert_eq!(cleared, before);
    undo.apply(&mut c).unwrap();
    assert_eq!(c, before);
}

#[test]
fn set_item_refuses_a_fallback_that_doesnt_validate() {
    let mut c = Config::from_toml(&config("", "", "")).unwrap();
    let op: Op = serde_json::from_value(serde_json::json!({
        "op": "set-item", "scene": "main", "index": 0,
        "fallback": { "source": "ghost" }
    }))
    .unwrap();
    let err = op.apply(&mut c).unwrap_err().to_string();
    assert!(
        err.contains("falls back to unknown source `ghost`"),
        "{err}"
    );
}
