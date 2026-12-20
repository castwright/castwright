// SPDX-License-Identifier: MIT OR Apache-2.0
//! The plugin API v1 JSON Schemas, built into the binary so a plugin's CI needs nothing but
//! the one file, and a validator over them.

use std::collections::HashMap;
use std::path::Path;

use boon::{Compiler, SchemaIndex, Schemas};
use serde_json::Value;

/// The `$id` prefix every v1 schema uses.
pub const BASE: &str =
    "https://raw.githubusercontent.com/castwright/castwright/main/schemas/plugin/v1/";

macro_rules! embed {
    ($($file:literal),* $(,)?) => {
        &[$(($file, include_str!(concat!("../../../schemas/plugin/v1/", $file)))),*]
    };
}

/// Every schema file in `schemas/plugin/v1/`. A test checks this list against the folder.
pub const FILES: &[(&str, &str)] = embed!(
    "chat-event.schema.json",
    "chat-get.schema.json",
    "chat-message.schema.json",
    "error.schema.json",
    "manifest.schema.json",
    "plugin-action.schema.json",
    "plugin-hello-result.schema.json",
    "plugin-hello.schema.json",
    "plugin-providers.schema.json",
    "plugin-shutdown.schema.json",
    "plugin-state.schema.json",
    "plugins-admin.schema.json",
    "plugins-invoke.schema.json",
    "points.schema.json",
    "publish-result.schema.json",
    "scope.schema.json",
    "stream-event.schema.json",
    "youtube-chat-feed.schema.json",
);

/// `index.json`: which schema checks each method's params and result and each event's data.
pub const INDEX: &str = include_str!("../../../schemas/plugin/v1/index.json");

/// Compiled schemas, by the name they're asked for: `file.schema.json`,
/// `file.schema.json#/$defs/x`, or `action:<id>` for an action's params schema.
pub struct Validator {
    schemas: Schemas,
    by_name: HashMap<String, SchemaIndex>,
    index: Value,
}

impl Validator {
    /// Every v1 schema and every entry in `index.json`, plus each action's params schema
    /// (`(action id, path)`). Compiling everything up front means a broken schema shows at
    /// start, and the compiler doesn't have to live past it.
    pub fn new(action_schemas: &[(String, std::path::PathBuf)]) -> Result<Validator, String> {
        let mut compiler = Compiler::new();
        compiler.enable_format_assertions();
        for (name, text) in FILES {
            let value: Value =
                serde_json::from_str(text).map_err(|e| format!("built-in {name}: {e}"))?;
            compiler
                .add_resource(&format!("{BASE}{name}"), value)
                .map_err(|e| format!("built-in {name}: {e}"))?;
        }
        let index: Value =
            serde_json::from_str(INDEX).map_err(|e| format!("built-in index.json: {e}"))?;

        let mut refs: Vec<String> = FILES.iter().map(|(n, _)| (*n).to_owned()).collect();
        for part in ["methods", "events"] {
            for (_, entry) in index[part].as_object().into_iter().flatten() {
                let targets: Vec<&Value> = match part {
                    "methods" => vec![&entry["params"], &entry["result"]],
                    _ => vec![entry],
                };
                refs.extend(
                    targets
                        .into_iter()
                        .filter_map(|t| t.as_str().map(str::to_owned)),
                );
            }
        }
        refs.push("plugin-action.schema.json#/$defs/result".into());

        let mut schemas = Schemas::new();
        let mut by_name = HashMap::new();
        for r in refs {
            let idx = compiler
                .compile(&format!("{BASE}{r}"), &mut schemas)
                .map_err(|e| format!("built-in {r}: {e:#}"))?;
            by_name.insert(r, idx);
        }
        for (action, path) in action_schemas {
            let text = std::fs::read_to_string(path)
                .map_err(|e| format!("action `{action}`: {}: {e}", path.display()))?;
            let value: Value = serde_json::from_str(&text)
                .map_err(|e| format!("action `{action}`: {}: {e}", path.display()))?;
            let url = file_url(path);
            compiler
                .add_resource(&url, value)
                .map_err(|e| format!("action `{action}`: {}: {e}", path.display()))?;
            let idx = compiler
                .compile(&url, &mut schemas)
                .map_err(|e| format!("action `{action}`: {}: {e:#}", path.display()))?;
            by_name.insert(format!("action:{action}"), idx);
        }
        Ok(Validator {
            schemas,
            by_name,
            index,
        })
    }

    /// Checks `instance` against a schema compiled in [`Validator::new`].
    pub fn check(&self, name: &str, instance: &Value) -> Result<(), String> {
        let idx = self
            .by_name
            .get(name)
            .ok_or_else(|| format!("no schema `{name}` (a bug in the fake)"))?;
        self.schemas
            .validate(instance, *idx)
            .map_err(|e| format!("{e:#}"))
    }

    pub fn has(&self, name: &str) -> bool {
        self.by_name.contains_key(name)
    }

    /// `index.json`'s params schema for a method: `Some(None)` when it takes none, `None` when
    /// the index doesn't list it.
    pub fn method_params(&self, method: &str) -> Option<Option<String>> {
        let m = self.index["methods"].get(method)?;
        Some(m["params"].as_str().map(str::to_owned))
    }

    /// `index.json`'s data schema for an event.
    pub fn event_data(&self, event: &str) -> Option<String> {
        self.index["events"][event].as_str().map(str::to_owned)
    }
}

/// A `file://` URL for a local path, so relative `$ref`s inside an action's schema resolve
/// against its own folder.
fn file_url(path: &Path) -> String {
    let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut s = abs.to_string_lossy().replace('\\', "/");
    if !s.starts_with('/') {
        // C:/… on Windows.
        s.insert(0, '/');
    }
    let mut out = String::from("file://");
    for c in s.chars() {
        match c {
            ' ' => out.push_str("%20"),
            '#' => out.push_str("%23"),
            '?' => out.push_str("%3F"),
            '%' => out.push_str("%25"),
            c => out.push(c),
        }
    }
    out
}
