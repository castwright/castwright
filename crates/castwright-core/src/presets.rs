// SPDX-License-Identifier: AGPL-3.0-or-later
//! Per-show stream info presets (§2.21, castwright/castwright#88): a saved title, tags, Twitch
//! category and YouTube description, picked before going live.
//!
//! ```toml
//! [[preset]]
//! id = "repair"
//! name = "Board repair"
//! title = "Fixing a {{job.device}}: {{job.fault}}"
//! tags = ["BoardRepair", "Soldering"]
//! [preset.twitch]
//! category = "Science & Technology"
//! [preset.youtube]
//! description = "Live from the bench."
//! privacy = "public"
//! ```
//!
//! `title` and `tags` go to every platform; a platform's own table adds its fields and can
//! override those two. Text fields can hold `{{key}}` placeholders, filled from the data
//! channel when the preset is applied. Only keys allowed on air are filled, so a customer's
//! name can't reach a stream title; the rest come out blank.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::model::Id;

/// One `[[preset]]` in the config.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Preset {
    pub id: Id,
    /// What the control page shows. Defaults to the id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    /// Twitch's fields (`title`, `category`, `tags`, `language`), as `POST /stream-info` takes
    /// them.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub twitch: Map<String, Value>,
    /// YouTube's fields (`title`, `description`, `privacy`, `tags`).
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub youtube: Map<String, Value>,
}

impl Preset {
    /// The name to show.
    pub fn label(&self) -> &str {
        self.name.as_deref().unwrap_or(self.id.as_str())
    }

    /// Every `{{key}}` the preset uses, in order, without repeats.
    pub fn keys(&self) -> Vec<String> {
        let mut keys = Vec::new();
        let mut add = |s: &str| {
            for k in crate::data::placeholders(s) {
                if !keys.contains(&k) {
                    keys.push(k);
                }
            }
        };
        self.title.iter().for_each(|t| add(t));
        self.tags.iter().flatten().for_each(|t| add(t));
        for v in self.twitch.values().chain(self.youtube.values()) {
            strings(v, &mut add);
        }
        keys
    }

    /// The change for `POST /stream-info`: `{"twitch": {…}, "youtube": {…}}`, with `value`
    /// filling each `{{key}}`. Only the platforms in `platforms` are included.
    pub fn change(&self, platforms: &[&str], value: impl Fn(&str) -> Option<Value>) -> Value {
        let fill = |s: &str| crate::data::fill(s, &value);
        let mut out = Map::new();
        for &platform in platforms {
            let own = match platform {
                "twitch" => &self.twitch,
                "youtube" => &self.youtube,
                _ => continue,
            };
            let mut fields = Map::new();
            if let Some(t) = &self.title {
                fields.insert("title".into(), Value::String(t.clone()));
            }
            if let Some(t) = &self.tags {
                fields.insert("tags".into(), t.clone().into());
            }
            fields.extend(own.clone());
            let fields: Map<String, Value> = fields
                .into_iter()
                .map(|(k, v)| (k, filled(v, &fill)))
                .collect();
            if !fields.is_empty() {
                out.insert(platform.into(), Value::Object(fields));
            }
        }
        Value::Object(out)
    }
}

/// `v` with `fill` run over every string in it. Tags left blank by an unset key are dropped.
fn filled(v: Value, fill: &impl Fn(&str) -> String) -> Value {
    match v {
        Value::String(s) => Value::String(fill(&s).trim().to_string()),
        Value::Array(a) => Value::Array(
            a.into_iter()
                .map(|v| filled(v, fill))
                .filter(|v| v.as_str() != Some(""))
                .collect(),
        ),
        other => other,
    }
}

fn strings(v: &Value, f: &mut impl FnMut(&str)) {
    match v {
        Value::String(s) => f(s),
        Value::Array(a) => a.iter().for_each(|v| strings(v, f)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn preset() -> Preset {
        toml::from_str(
            r#"
            id = "repair"
            title = "Fixing a {{job.device}} {{job.customer}}"
            tags = ["BoardRepair", "{{job.brand}}"]
            [twitch]
            category = "Science & Technology"
            [youtube]
            title = "{{job.device}} repair"
            description = "Now playing: {{nowplaying.title}}"
            privacy = "public"
            "#,
        )
        .unwrap()
    }

    #[test]
    fn shared_fields_go_to_each_platform_and_platform_fields_win() {
        let data = |k: &str| match k {
            "job.device" => Some(json!("MacBook")),
            "nowplaying.title" => Some(json!("Song")),
            _ => None,
        };
        let c = preset().change(&["twitch", "youtube"], data);
        assert_eq!(
            c,
            json!({
                "twitch": {
                    "title": "Fixing a MacBook",
                    "tags": ["BoardRepair"],
                    "category": "Science & Technology",
                },
                "youtube": {
                    "title": "MacBook repair",
                    "tags": ["BoardRepair"],
                    "description": "Now playing: Song",
                    "privacy": "public",
                },
            })
        );
        let only = preset().change(&["twitch"], data);
        assert!(only.get("youtube").is_none());
    }

    #[test]
    fn keys_lists_every_placeholder_once() {
        assert_eq!(
            preset().keys(),
            [
                "job.device",
                "job.customer",
                "job.brand",
                "nowplaying.title"
            ]
        );
        assert_eq!(preset().label(), "repair");
    }
}
