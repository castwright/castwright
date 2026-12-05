// SPDX-License-Identifier: AGPL-3.0-or-later
//! Stream types (§2.16, castwright/castwright#163): a start scene and a desk layout per kind of
//! show, picked by a keyword in the stream title.
//!
//! ```toml
//! [[stream_type]]
//! id = "repair"
//! name = "Board repair"
//! keywords = ["repair", "board fix"]
//! scene = "bench"
//! layout = "repair"
//! ```
//!
//! Keywords match whole words, ignoring case, and a keyword can be several words. The first
//! `[[stream_type]]` in the file that matches wins. `scene` and `layout` are both optional: a
//! type without `layout` keeps the profile's desk layout. The engine only changes the scene
//! off air; see `castwright_api`.

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::model::Id;

/// One `[[stream_type]]` in the config.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamType {
    pub id: Id,
    /// What the desk shows. Defaults to the id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Words or phrases that pick this type when they're in the title.
    #[serde(default)]
    pub keywords: Vec<String>,
    /// The scene to put on program when this type is picked off air.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scene: Option<Id>,
    /// The desk layout to show: a key in the same store as the profiles' layouts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<String>,
}

impl StreamType {
    /// The name to show.
    pub fn label(&self) -> &str {
        self.name.as_deref().unwrap_or(self.id.as_str())
    }

    /// Whether any keyword is in `title`, as whole words.
    pub fn matches(&self, title: &str) -> bool {
        let title = words(title);
        self.keywords.iter().any(|k| {
            let k = words(k);
            !k.is_empty() && title.windows(k.len()).any(|w| w == k.as_slice())
        })
    }
}

/// The lowercase words of `s`: runs of letters and digits.
fn words(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Whether `key` can name a layout file: letters, digits, `-` and `_`, at most 64.
pub fn layout_key_ok(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// What's wrong with a `[[stream_type]]`, in plain English.
pub(crate) fn problems(c: &Config) -> Vec<String> {
    let mut out = Vec::new();
    for t in &c.stream_types {
        let who = format!("stream type `{}`", t.id);
        if t.keywords.is_empty() {
            out.push(format!(
                "{who} has no keywords, so no title can pick it: add `keywords = [\"…\"]`"
            ));
        }
        for k in &t.keywords {
            if words(k).is_empty() {
                out.push(format!(
                    "{who} has the keyword {k:?}, which has no letters or digits to match"
                ));
            }
        }
        if let Some(s) = &t.scene
            && c.scene(s).is_none()
        {
            out.push(format!(
                "{who} starts on scene `{s}`, which isn't in the config"
            ));
        }
        if let Some(l) = &t.layout
            && !layout_key_ok(l)
        {
            out.push(format!(
                "{who} has the layout `{l}`: use letters, digits, - and _ (at most 64)"
            ));
        }
    }
    out
}

impl Config {
    pub fn stream_type(&self, id: &Id) -> Option<&StreamType> {
        self.stream_types.iter().find(|t| &t.id == id)
    }

    /// The stream type `title` picks: the first whose keyword is in it.
    pub fn stream_type_for(&self, title: &str) -> Option<&StreamType> {
        self.stream_types.iter().find(|t| t.matches(title))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = r##"
        schema_version = 1
        [[source]]
        id = "bars"
        name = "Bars"
        kind = "color"
        color = "#3050a0"
        [[scene]]
        id = "bench"
        name = "Bench"
        items = [{ source = "bars" }]
        [[scene]]
        id = "chat"
        name = "Chat"
        items = [{ source = "bars" }]

        [[stream_type]]
        id = "repair"
        name = "Board repair"
        keywords = ["repair", "board fix"]
        scene = "bench"
        layout = "repair"

        [[stream_type]]
        id = "chat"
        keywords = ["Q&A", "chat", "repair cafe"]
        scene = "chat"
    "##;

    fn config() -> Config {
        Config::from_toml(CONFIG).unwrap()
    }

    fn picked(title: &str) -> Option<String> {
        config()
            .stream_type_for(title)
            .map(|t| t.id.as_str().to_string())
    }

    #[test]
    fn keywords_match_whole_words_ignoring_case() {
        assert_eq!(picked("PS5 REPAIR: no HDMI").as_deref(), Some("repair"));
        assert_eq!(picked("Fixing a #repair").as_deref(), Some("repair"));
        assert_eq!(
            picked("Repairing a PS5"),
            None,
            "part of a word isn't the word"
        );
        assert_eq!(picked("Sunday chat").as_deref(), Some("chat"));
        assert_eq!(picked("chatty Sunday"), None);
        assert_eq!(picked(""), None);
    }

    #[test]
    fn a_keyword_can_be_several_words() {
        assert_eq!(picked("Quick  board-fix today").as_deref(), Some("repair"));
        assert_eq!(picked("board games, fix later"), None);
        // `Q&A` is the words "q" and "a" in a row.
        assert_eq!(picked("Q & A night").as_deref(), Some("chat"));
    }

    #[test]
    fn the_first_type_in_the_file_wins() {
        // "repair cafe" names chat, but "repair" already picked the first type.
        assert_eq!(picked("Repair cafe live").as_deref(), Some("repair"));
    }

    #[test]
    fn types_round_trip_and_have_labels() {
        let c = config();
        let text = c.to_toml().unwrap();
        assert_eq!(
            Config::from_toml(&text).unwrap().stream_types,
            c.stream_types
        );
        assert_eq!(c.stream_types[0].label(), "Board repair");
        assert_eq!(c.stream_types[1].label(), "chat");
        assert!(c.stream_type(&Id::new("chat")).is_some());
    }

    #[test]
    fn bad_stream_types_are_explained() {
        let bad = r#"
            schema_version = 1
            [[scene]]
            id = "bench"
            name = "Bench"
            [[stream_type]]
            id = "a"
            [[stream_type]]
            id = "b"
            keywords = ["  ", "ok"]
            scene = "nope"
            layout = "../x"
            [[stream_type]]
            id = "b"
            keywords = ["x"]
        "#;
        let c: Config = toml::from_str(bad).unwrap();
        let msgs: Vec<String> = c.validate().iter().map(|p| p.to_string()).collect();
        let has = |s: &str| msgs.iter().any(|m| m.contains(s));
        assert!(
            has("stream type `a` has no keywords, so no title can pick it"),
            "{msgs:#?}"
        );
        assert!(
            has("keyword \"  \", which has no letters or digits"),
            "{msgs:#?}"
        );
        assert!(
            has("stream type `b` starts on scene `nope`, which isn't in the config"),
            "{msgs:#?}"
        );
        assert!(
            has("has the layout `../x`: use letters, digits"),
            "{msgs:#?}"
        );
        assert!(
            has("stream type id `b` is used more than once"),
            "{msgs:#?}"
        );
    }

    #[test]
    fn layout_keys_are_file_safe() {
        assert!(layout_key_ok("repair_2-b"));
        assert!(!layout_key_ok(""));
        assert!(!layout_key_ok("a/b"));
        assert!(!layout_key_ok(&"x".repeat(65)));
    }
}
