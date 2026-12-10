// SPDX-License-Identifier: AGPL-3.0-or-later
//! Rig profiles: what each profile runs, the switch as an edit, and that nothing of one
//! profile shows up in another's view.
use castwright_core::edit::{Document, EditError, Op};
use castwright_core::model::Id;
use castwright_core::{Config, ConfigError, Problem};
use pretty_assertions::assert_eq;

const PROFILES: &str = include_str!("fixtures/profiles.toml");
const BENCH: &str = include_str!("fixtures/bench.toml");

fn id(s: &str) -> Id {
    Id::new(s)
}

fn ids<'a>(it: impl Iterator<Item = &'a Id>) -> Vec<&'a str> {
    it.map(Id::as_str).collect()
}

fn problems(text: &str) -> Vec<Problem> {
    match Config::from_toml(text) {
        Err(ConfigError::Invalid(p)) => p,
        other => panic!("expected validation problems, got {other:?}"),
    }
}

#[test]
fn the_first_profile_runs_by_default() {
    let c = Config::from_toml(PROFILES).unwrap();
    assert_eq!(c.active().unwrap().id, id("bench"));
    let run = c.running();
    assert_eq!(
        ids(run.sources.iter().map(|s| &s.id)),
        ["logo", "pixy", "mic"]
    );
    assert_eq!(ids(run.scenes.iter().map(|s| &s.id)), ["bench-main"]);
    assert_eq!(ids(run.outputs.iter().map(|o| &o.id)), ["twitch"]);
    assert_eq!(run.starting_scene().unwrap().id, id("bench-main"));
    assert_eq!(run.active_profile, Some(id("bench")));
}

#[test]
fn a_config_without_profiles_runs_whole() {
    let c = Config::from_toml(BENCH).unwrap();
    assert!(c.active().is_none());
    assert_eq!(c.running(), c);
}

#[test]
fn switching_is_an_edit_with_an_exact_inverse() {
    let mut doc = Document::unsaved(Config::from_toml(PROFILES).unwrap());
    let change = doc
        .apply(Op::SwitchProfile {
            profile: Some(id("test")),
        })
        .unwrap();
    assert_eq!(
        change.op,
        Op::SwitchProfile {
            profile: Some(id("test"))
        }
    );
    let run = doc.config().running();
    assert_eq!(ids(run.sources.iter().map(|s| &s.id)), ["logo", "bars"]);
    assert_eq!(ids(run.scenes.iter().map(|s| &s.id)), ["test-card"]);
    assert_eq!(ids(run.outputs.iter().map(|o| &o.id)), ["loopback"]);
    assert_eq!(run.starting_scene().unwrap().id, id("test-card"));

    let undone = doc.undo().unwrap();
    assert_eq!(undone.op, Op::SwitchProfile { profile: None });
    assert_eq!(doc.config().active().unwrap().id, id("bench"));
    assert_eq!(doc.config(), &Config::from_toml(PROFILES).unwrap());
}

#[test]
fn nothing_of_one_profile_leaks_into_another() {
    let c = Config::from_toml(PROFILES).unwrap();
    for p in &c.profiles {
        let view = c.for_profile(p);
        for s in &view.sources {
            assert!(
                s.profiles.is_empty() || s.profiles.contains(&p.id),
                "{}",
                s.id
            );
        }
        for s in &view.scenes {
            assert!(
                s.profiles.is_empty() || s.profiles.contains(&p.id),
                "{}",
                s.id
            );
        }
        // Destinations and their keys are the leak that matters most.
        for o in &view.outputs {
            assert!(o.profiles.contains(&p.id), "{} leaks into {}", o.id, p.id);
        }
    }
    let test = c.for_profile(c.profile(&id("test")).unwrap());
    let keys: Vec<_> = test
        .outputs
        .iter()
        .filter_map(|o| match &o.kind {
            castwright_core::model::OutputKind::Rtmp { stream_key_ref, .. } => {
                Some(stream_key_ref.clone())
            }
            _ => None,
        })
        .collect();
    assert!(keys.is_empty(), "the test rig must not see BENCH's keys");
}

#[test]
fn switching_to_an_unknown_profile_is_refused() {
    let mut doc = Document::unsaved(Config::from_toml(PROFILES).unwrap());
    assert!(matches!(
        doc.apply(Op::SwitchProfile {
            profile: Some(id("dj"))
        }),
        Err(EditError::NoProfile(p)) if p == id("dj")
    ));
    let mut bare = Document::unsaved(Config::from_toml(BENCH).unwrap());
    assert!(matches!(
        bare.apply(Op::SwitchProfile { profile: None }),
        Err(EditError::NoProfiles)
    ));
}

#[test]
fn the_switch_round_trips_as_json() {
    let op: Op = serde_json::from_str(r#"{"op":"switch-profile","profile":"test"}"#).unwrap();
    assert_eq!(
        op,
        Op::SwitchProfile {
            profile: Some(id("test"))
        }
    );
}

#[test]
fn unknown_profile_names_are_problems() {
    let text = PROFILES
        .replace(
            "profiles = [\"test\"]\n\n[[scene]]",
            "profiles = [\"tset\"]\n\n[[scene]]",
        )
        .replacen(
            "schema_version = 1",
            "schema_version = 1\nactive_profile = \"dj\"",
            1,
        );
    let p = problems(&text);
    assert!(p.contains(&Problem::UnknownProfile {
        owner: "source `bars`".into(),
        profile: id("tset"),
    }));
    assert!(p.contains(&Problem::UnknownActiveProfile { profile: id("dj") }));
}

#[test]
fn a_profile_scene_may_not_use_another_profiles_source() {
    // The test card shows the PIXY, which only BENCH has.
    let text = PROFILES.replacen("  source = \"bars\"", "  source = \"pixy\"", 1);
    let p = problems(&text);
    assert_eq!(
        p,
        vec![Problem::InProfile {
            profile: id("test"),
            problem: Box::new(Problem::UnknownSource {
                scene: id("test-card"),
                index: 0,
                source: id("pixy"),
            }),
        }]
    );
    assert_eq!(
        p[0].to_string(),
        "in profile `test`: scene `test-card` item 0 uses unknown source `pixy`"
    );
}

#[test]
fn a_profile_starts_on_one_of_its_own_scenes() {
    let text = PROFILES.replacen(
        "name = \"Test rig\"",
        "name = \"Test rig\"\nprogram_scene = \"bench-main\"",
        1,
    );
    assert!(problems(&text).contains(&Problem::ProfileProgramScene {
        profile: id("test"),
        scene: id("bench-main"),
    }));
}

#[test]
fn tags_survive_a_round_trip() {
    let c = Config::from_toml(PROFILES).unwrap();
    let back = Config::from_toml(&c.to_toml().unwrap()).unwrap();
    assert_eq!(back, c);
    assert!(c.sources.iter().all(|s| s.extra.is_empty()));
    assert!(c.outputs.iter().all(|o| o.extra.is_empty()));
}

/// The shipped Mac rigs (#366): DJ and Venue as profiles of one config.
const MACS: &str = include_str!("../../../rigs/macs.toml");

#[test]
fn the_mac_rigs_load_and_each_runs_its_own_rig() {
    use castwright_core::model::{OutputKind, SourceKind};
    let c = Config::from_toml(MACS).unwrap();
    assert_eq!(ids(c.profiles.iter().map(|p| &p.id)), ["dj", "venue"]);

    let dj = c.for_profile(&c.profiles[0]);
    assert_eq!(dj.starting_scene().unwrap().id, id("dj-main"));
    let kinds = |cfg: &Config| -> Vec<&'static str> {
        cfg.sources
            .iter()
            .map(|s| match s.kind {
                SourceKind::Screen { .. } => "screen",
                SourceKind::Camera { .. } => "camera",
                SourceKind::AudioInput { .. } => "audio-input",
                SourceKind::Image { .. } => "image",
                SourceKind::Color { .. } => "color",
                _ => "other",
            })
            .collect()
    };
    assert_eq!(
        kinds(&dj),
        [
            "image",
            "color",
            "screen",
            "camera",
            "audio-input",
            "audio-input"
        ]
    );
    assert_eq!(
        ids(dj.outputs.iter().map(|o| &o.id)),
        ["dj-twitch", "dj-youtube", "dj-recording"]
    );

    let venue = c.for_profile(&c.profiles[1]);
    assert_eq!(venue.starting_scene().unwrap().id, id("venue-main"));
    assert_eq!(kinds(&venue), ["image", "color", "camera", "audio-input"]);
    let outs: Vec<_> = venue.outputs.iter().collect();
    assert!(matches!(outs[0].kind, OutputKind::Srt { .. }));
    assert!(matches!(outs[1].kind, OutputKind::Recording { .. }));
    // One encode on the Intel Mac: the recording takes the stream's encoder, so it remuxes.
    assert_eq!(outs[0].encoder, outs[1].encoder);
    let enc = venue
        .encoders
        .iter()
        .find(|e| e.id == outs[0].encoder)
        .unwrap();
    // Within #364's software budget even if VideoToolbox isn't there: 720p30.
    assert!(u64::from(enc.width) * u64::from(enc.height) * u64::from(enc.fps) <= 1280 * 720 * 30);

    // Nothing of one rig runs in the other.
    for s in &venue.sources {
        assert!(!s.id.as_str().starts_with("dj-"), "{}", s.id.as_str());
    }
    for s in &dj.sources {
        assert!(!s.id.as_str().starts_with("venue-"), "{}", s.id.as_str());
    }
}
