// SPDX-License-Identifier: AGPL-3.0-or-later
//! Scene switch rules and transitions (#569): **when** program switches by itself, kept apart
//! from **how** it switches.
//!
//! Rules live on the scene they fire from, as an ordered list like audio filters. A scene
//! with no rules is never switched away from by a rule, so a scene picked by hand stays put.
//! Show-wide `[[switch]]` rules fire from any scene, after the scene's own. The first rule
//! that matches wins.
//!
//! ```toml
//! [transition]                 # the show default: cut unless set
//! type = "fade"
//! ms = 300
//!
//! [[scene]]
//! id = "overhead"
//! transition = { type = "fade", ms = 500 }   # switching *into* this scene
//! [[scene.switch]]
//! when = "arm-in"
//! to = "scope"
//! [[scene.switch]]
//! when = "source-lost"
//! source = "mevo"
//! to = "pixy-cam"
//!
//! [[scene]]
//! id = "intro"
//! [[scene.switch]]
//! when = "after"
//! seconds = 90
//! to = "overhead"
//! transition = { type = "fade", ms = 800 }   # this rule only
//!
//! [[switch]]                   # from any scene
//! when = "focus"
//! app = "openboardview"
//! to = "board"
//! ```
//!
//! A switch's transition is the rule's, else the target scene's, else the show's, else a cut.
//! Switches by hand that don't name a transition take the scene's or the show's the same way.
//!
//! `arm-in` and `arm-parked` read the arm detector in `[auto_switch]` ([`crate::auto_switch`]),
//! which stays a sensor: source, mat, interval, hold and calibration. Its older
//! `scope_scene`, `overhead_scene`, `apps` and `hud` still work and are read as the matching
//! rules ([`legacy_rules`]).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::model::Id;

/// The longest transition, as the API caps a fade.
pub const MAX_TRANSITION_MS: u32 = 10_000;
/// The longest `after`: a day.
const MAX_AFTER_SECONDS: u32 = 86_400;
/// How long a source must be down before `source-lost` fires, when the rule doesn't say.
pub const DEFAULT_LOST_MS: u32 = 2_000;
const MAX_LOST_MS: u32 = 600_000;

/// How a switch looks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum TransitionSpec {
    #[default]
    Cut,
    Fade {
        #[serde(default = "default_fade_ms")]
        ms: u32,
    },
}

fn default_fade_ms() -> u32 {
    300
}

impl TransitionSpec {
    fn problem(&self, at: &str) -> Option<String> {
        match self {
            Self::Fade { ms } if *ms > MAX_TRANSITION_MS => Some(format!(
                "{at}: a fade is at most {MAX_TRANSITION_MS} ms, not {ms}"
            )),
            _ => None,
        }
    }
}

/// What makes a rule fire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "when", rename_all = "kebab-case")]
pub enum When {
    /// The scope arm swung in (the `[auto_switch]` detector).
    ArmIn,
    /// The scope arm parked.
    ArmParked,
    /// An app got focus: its window class or desktop file name, any case.
    Focus { app: String },
    /// This long on program in this scene. Once per visit.
    After { seconds: u32 },
    /// `source` has been down `after_ms`. Once per visit.
    SourceLost {
        source: Id,
        #[serde(default = "default_lost_ms", skip_serializing_if = "is_default_lost")]
        after_ms: u32,
    },
}

fn default_lost_ms() -> u32 {
    DEFAULT_LOST_MS
}
fn is_default_lost(v: &u32) -> bool {
    *v == DEFAULT_LOST_MS
}

impl When {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::ArmIn => "arm-in",
            Self::ArmParked => "arm-parked",
            Self::Focus { .. } => "focus",
            Self::After { .. } => "after",
            Self::SourceLost { .. } => "source-lost",
        }
    }
}

/// One rule: when it fires, where program goes, and optionally how.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitchRule {
    #[serde(flatten)]
    pub when: When,
    pub to: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition: Option<TransitionSpec>,
}

/// Where a rule sends program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Scene(Id),
    /// The legacy HUD: whichever camera scene the arm says.
    Camera,
}

/// A rule as the engine runs it: config rules, and `[auto_switch]`'s older keys read as rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub when: When,
    pub to: Target,
    pub transition: Option<TransitionSpec>,
}

impl From<&SwitchRule> for Rule {
    fn from(r: &SwitchRule) -> Self {
        Self {
            when: r.when.clone(),
            to: Target::Scene(r.to.clone()),
            transition: r.transition,
        }
    }
}

/// The rules that may fire while `scene` is on program, in the order they're tried: the
/// scene's own, the show-wide ones, then `[auto_switch]`'s older keys.
pub fn rules_for(config: &Config, scene: &str) -> Vec<Rule> {
    let own = config
        .scenes
        .iter()
        .find(|s| s.id.as_str() == scene)
        .map(|s| s.switch.as_slice())
        .unwrap_or_default();
    let mut out: Vec<Rule> = own.iter().map(Rule::from).collect();
    out.extend(config.switch.iter().map(Rule::from));
    out.extend(legacy_rules(config, scene));
    out
}

/// `[auto_switch]`'s `scope_scene`/`overhead_scene`, `apps` and `hud` as rules from `scene`:
/// arm in from the overhead scene goes to the scope scene and back when it parks; an app in
/// `apps` goes to its scene from anywhere; the HUD goes to whichever camera the arm says.
pub fn legacy_rules(config: &Config, scene: &str) -> Vec<Rule> {
    let Some(a) = &config.auto_switch else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let (Some(scope), Some(overhead)) = (&a.scope_scene, &a.overhead_scene) {
        if overhead.as_str() == scene {
            out.push(Rule {
                when: When::ArmIn,
                to: Target::Scene(scope.clone()),
                transition: None,
            });
        }
        if scope.as_str() == scene {
            out.push(Rule {
                when: When::ArmParked,
                to: Target::Scene(overhead.clone()),
                transition: None,
            });
        }
    }
    for (app, to) in &a.apps {
        out.push(Rule {
            when: When::Focus { app: app.clone() },
            to: Target::Scene(to.clone()),
            transition: None,
        });
    }
    if a.scope_scene.is_some() || a.overhead_scene.is_some() {
        out.push(Rule {
            when: When::Focus { app: a.hud.clone() },
            to: Target::Camera,
            transition: None,
        });
    }
    out
}

/// Whether anything can fire: a scene with rules, show-wide rules, or the older keys.
pub fn any_rules(config: &Config) -> bool {
    !config.switch.is_empty()
        || config.scenes.iter().any(|s| !s.switch.is_empty())
        || config.auto_switch.as_ref().is_some_and(|a| {
            a.scope_scene.is_some() || a.overhead_scene.is_some() || !a.apps.is_empty()
        })
}

/// How a switch to `to` looks: `rule`'s transition, else the scene's, else the show's.
pub fn transition_to(config: &Config, to: &str, rule: Option<TransitionSpec>) -> TransitionSpec {
    rule.or_else(|| {
        config
            .scenes
            .iter()
            .find(|s| s.id.as_str() == to)
            .and_then(|s| s.transition)
    })
    .or(config.transition)
    .unwrap_or_default()
}

/// What's wrong with the transitions and rules, in plain words.
pub fn problems(config: &Config) -> Vec<String> {
    let mut out = Vec::new();
    let scenes: BTreeSet<&Id> = config.scenes.iter().map(|s| &s.id).collect();
    let sources: BTreeSet<&Id> = config.sources.iter().map(|s| &s.id).collect();
    let arm = config.auto_switch.is_some();
    if let Some(p) = config.transition.and_then(|t| t.problem("transition")) {
        out.push(p);
    }
    let mut rules_out = Vec::new();
    let mut check = |at: String, from: Option<&Id>, r: &SwitchRule| {
        let out = &mut rules_out;
        if !scenes.contains(&r.to) {
            out.push(format!("{at}: to `{}` isn't a scene", r.to));
        }
        if from == Some(&r.to) {
            out.push(format!("{at}: switches to its own scene"));
        }
        if let Some(p) = r.transition.and_then(|t| t.problem(&at)) {
            out.push(p);
        }
        match &r.when {
            When::ArmIn | When::ArmParked if !arm => out.push(format!(
                "{at}: `{}` needs the arm detector in [auto_switch]",
                r.when.kind()
            )),
            When::Focus { app } if app.trim().is_empty() => {
                out.push(format!("{at}: focus needs an app"));
            }
            When::After { seconds } if !(1..=MAX_AFTER_SECONDS).contains(seconds) => {
                out.push(format!(
                    "{at}: after is 1 to {MAX_AFTER_SECONDS} seconds, not {seconds}"
                ));
            }
            When::SourceLost { source, after_ms } => {
                if !sources.contains(source) {
                    out.push(format!("{at}: source `{source}` isn't a source"));
                }
                if *after_ms > MAX_LOST_MS {
                    out.push(format!(
                        "{at}: after_ms is at most {MAX_LOST_MS}, not {after_ms}"
                    ));
                }
            }
            _ => {}
        }
    };
    for s in &config.scenes {
        if let Some(p) = s
            .transition
            .and_then(|t| t.problem(&format!("scene `{}` transition", s.id)))
        {
            out.push(p);
        }
    }
    for s in &config.scenes {
        for (i, r) in s.switch.iter().enumerate() {
            check(format!("scene `{}` switch {}", s.id, i + 1), Some(&s.id), r);
        }
    }
    for (i, r) in config.switch.iter().enumerate() {
        check(format!("switch {}", i + 1), None, r);
    }
    out.extend(rules_out);
    out
}

/// Every rule kind with its settings, for editors (`GET /auto-switch/kinds`).
pub fn kinds() -> serde_json::Value {
    serde_json::json!({
        "kinds": [
            { "when": "arm-in", "about": "The scope arm swung in, as the [auto_switch] detector sees it.", "params": [] },
            { "when": "arm-parked", "about": "The scope arm parked.", "params": [] },
            { "when": "focus", "about": "An app got focus: its window class or desktop file name, any case.",
              "params": [{ "name": "app", "type": "string" }] },
            { "when": "after", "about": "This long on program in this scene. Once per visit.",
              "params": [{ "name": "seconds", "type": "number", "min": 1, "max": MAX_AFTER_SECONDS }] },
            { "when": "source-lost", "about": "A source has been down this long. Once per visit.",
              "params": [
                  { "name": "source", "type": "source" },
                  { "name": "after_ms", "type": "number", "default": DEFAULT_LOST_MS, "min": 0, "max": MAX_LOST_MS }
              ] }
        ],
        "transitions": [
            { "type": "cut", "params": [] },
            { "type": "fade", "params": [{ "name": "ms", "type": "number", "default": 300, "min": 0, "max": MAX_TRANSITION_MS }] }
        ]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = r##"
schema_version = 1
[[source]]
id = "mevo"
name = "Mevo"
kind = "color"
color = "#000000"
[[scene]]
id = "scope"
name = "Scope"
[[scene]]
id = "overhead"
name = "Overhead"
[[scene]]
id = "intro"
name = "Intro"
"##;

    fn parse(extra: &str) -> Result<Config, crate::ConfigError> {
        Config::from_toml(&format!("{BASE}\n{extra}"))
    }

    #[test]
    fn rules_and_transitions_round_trip() {
        let c = parse(
            r#"
[transition]
type = "fade"
ms = 250

[[switch]]
when = "focus"
app = "openboardview"
to = "scope"

[auto_switch]
source = "mevo"
"#,
        )
        .unwrap();
        // Scene tables come after the top-level ones in TOML, so add rules through the model.
        let mut c = c;
        let intro = c
            .scenes
            .iter_mut()
            .find(|s| s.id.as_str() == "intro")
            .unwrap();
        intro.switch.push(SwitchRule {
            when: When::After { seconds: 90 },
            to: Id::new("overhead"),
            transition: Some(TransitionSpec::Fade { ms: 800 }),
        });
        intro.transition = Some(TransitionSpec::Cut);
        let overhead = c
            .scenes
            .iter_mut()
            .find(|s| s.id.as_str() == "overhead")
            .unwrap();
        overhead.switch.push(SwitchRule {
            when: When::SourceLost {
                source: Id::new("mevo"),
                after_ms: DEFAULT_LOST_MS,
            },
            to: Id::new("intro"),
            transition: None,
        });
        overhead.switch.push(SwitchRule {
            when: When::ArmIn,
            to: Id::new("scope"),
            transition: None,
        });
        let text = toml::to_string(&c).unwrap();
        assert!(text.contains("when = \"after\""), "{text}");
        assert!(
            !text.contains("after_ms"),
            "defaults aren't written: {text}"
        );
        let back = Config::from_toml(&text).unwrap();
        assert_eq!(back, c);
        assert_eq!(back.transition, Some(TransitionSpec::Fade { ms: 250 }));
    }

    #[test]
    fn scene_rules_parse_from_toml() {
        let c = Config::from_toml(&format!(
            "{BASE}\n[[scene]]\nid = \"board\"\nname = \"Board\"\ntransition = {{ type = \"fade\", ms = 500 }}\n[[scene.switch]]\nwhen = \"after\"\nseconds = 5\nto = \"intro\"\n"
        ))
        .unwrap();
        let board = c.scenes.iter().find(|s| s.id.as_str() == "board").unwrap();
        assert_eq!(board.transition, Some(TransitionSpec::Fade { ms: 500 }));
        assert_eq!(board.switch[0].when, When::After { seconds: 5 });
        assert_eq!(rules_for(&c, "board").len(), 1);
        assert!(
            rules_for(&c, "intro").is_empty(),
            "a scene with no rules stays put"
        );
    }

    #[test]
    fn the_transition_is_the_rules_then_the_scenes_then_the_shows() {
        let mut c = parse("[transition]\ntype = \"fade\"\nms = 250\n").unwrap();
        assert_eq!(
            transition_to(&c, "scope", None),
            TransitionSpec::Fade { ms: 250 }
        );
        c.scenes[0].transition = Some(TransitionSpec::Cut);
        assert_eq!(transition_to(&c, "scope", None), TransitionSpec::Cut);
        assert_eq!(
            transition_to(&c, "scope", Some(TransitionSpec::Fade { ms: 9 })),
            TransitionSpec::Fade { ms: 9 }
        );
        c.transition = None;
        assert_eq!(
            transition_to(&c, "overhead", None),
            TransitionSpec::Cut,
            "a cut by default"
        );
    }

    #[test]
    fn auto_switch_keys_are_read_as_rules() {
        let c = parse(
            r#"[auto_switch]
source = "mevo"
scope_scene = "scope"
overhead_scene = "overhead"
[auto_switch.apps]
pulseview = "intro"
"#,
        )
        .unwrap();
        let from_overhead = rules_for(&c, "overhead");
        assert_eq!(from_overhead[0].when, When::ArmIn);
        assert_eq!(from_overhead[0].to, Target::Scene(Id::new("scope")));
        assert!(from_overhead.iter().all(|r| r.when != When::ArmParked));
        assert_eq!(rules_for(&c, "scope")[0].when, When::ArmParked);
        let from_intro = rules_for(&c, "intro");
        assert!(
            from_intro
                .iter()
                .all(|r| !matches!(r.when, When::ArmIn | When::ArmParked))
        );
        assert!(from_intro.contains(&Rule {
            when: When::Focus {
                app: "benchhud".into()
            },
            to: Target::Camera,
            transition: None,
        }));
        assert!(any_rules(&c));
        assert!(!any_rules(&parse("").unwrap()));
    }

    #[test]
    fn bad_rules_are_problems() {
        let mut c = parse("").unwrap();
        c.transition = Some(TransitionSpec::Fade { ms: 20_000 });
        let rules = [
            When::ArmIn,
            When::Focus { app: " ".into() },
            When::After { seconds: 0 },
            When::SourceLost {
                source: Id::new("ghost"),
                after_ms: 1,
            },
        ];
        for when in rules {
            c.scenes[0].switch.push(SwitchRule {
                when,
                to: Id::new("scope"),
                transition: None,
            });
        }
        c.switch.push(SwitchRule {
            when: When::After { seconds: 1 },
            to: Id::new("nope"),
            transition: Some(TransitionSpec::Fade { ms: 10_001 }),
        });
        let all = problems(&c).join("\n");
        for want in [
            "transition: a fade is at most",
            "scene `scope` switch 1: switches to its own scene",
            "scene `scope` switch 1: `arm-in` needs the arm detector",
            "scene `scope` switch 2: focus needs an app",
            "scene `scope` switch 3: after is 1 to",
            "scene `scope` switch 4: source `ghost` isn't a source",
            "switch 1: to `nope` isn't a scene",
            "switch 1: a fade is at most",
        ] {
            assert!(all.contains(want), "{want} in\n{all}");
        }
        // And the config as a whole refuses them.
        assert!(Config::from_toml(&toml::to_string(&c).unwrap()).is_err());
    }
}
