// SPDX-License-Identifier: AGPL-3.0-or-later
//! Plugins (#234, Phase 2e #231): manifests, discovery, and what the engine config says
//! about each one. The spec is `docs/plugin-api.md` §2, §5, §6 and §10.
//!
//! - A plugin is a folder `<config>/castwright/plugins/<id>/` holding a
//!   `castwright-plugin.toml` ([`Manifest`]). [`Registry`] scans the folder at start and on
//!   `plugins.rescan`. A folder without a manifest is ignored. A bad manifest is
//!   [`State::Invalid`] with the reason, never an error that stops the engine.
//! - `[plugins.<id>]` in the engine config ([`PluginConfig`]): `enabled`, `granted`, and
//!   for an attached plugin `token`, the id of its extra token (#233). The grant a plugin
//!   holds is `granted` intersected with its manifest.
//! - The manifest is the ceiling. `asked` records the manifest's permissions when the grant
//!   was approved. A manifest that later asks for something outside `asked` puts the plugin
//!   in [`State::NeedsApproval`], and it stays off until someone approves again.
//! - `[providers]` ([`Providers`]): who provides chat, events, viewers and subs per
//!   platform. Read here; used from #238.
//!
//! Both config tables are read leniently, like `[goals.rates]`: a bad entry is a warning and
//! is skipped, never a startup failure.
//!
//! Only the states discovery decides are set here: `found`, `invalid`, `needs-approval` and
//! `enabled`. The supervisor (#235) moves enabled plugins on through the running states with
//! [`Registry::set_state`], and a rescan keeps those as long as nothing about the plugin
//! changed.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The manifest's file name in each plugin's folder.
pub const MANIFEST: &str = "castwright-plugin.toml";

/// The plugin API majors this engine speaks, newest first (`docs/plugin-api.md` §13).
pub const API_MAJORS: &[&str] = &["1"];

/// A manifest bigger than this is refused unread.
pub const MAX_MANIFEST: u64 = 64 * 1024;

/// Every scope a manifest may ask for: `schemas/plugin/v1/scope.schema.json`'s list. `admin`
/// is never grantable to a plugin, so it isn't here.
pub const SCOPES: &[&str] = &[
    "state:read",
    "data:read",
    "data:write:own",
    "chat:publish",
    "chat:read",
    "chat:feed:youtube",
    "events:publish:twitch",
    "events:publish:youtube",
    "events:publish:external",
    "events:read",
    "actions:provide",
    "actions:invoke",
    "points:read",
    "points:spend",
    "points:award",
    "sources:provide",
    "docks:provide",
    "scenes:switch",
    "scenes:edit",
    "live:control",
    "record:control",
    "stream-info:write",
    "audio:write",
    "audio:duck",
    "audio:monitor",
    "themes:write",
];

/// The provider slots (`docs/plugin-api.md` §10): `<kind>.<platform>`.
pub const SLOTS: &[&str] = &[
    "chat.twitch",
    "chat.youtube",
    "events.twitch",
    "events.youtube",
    "viewers.twitch",
    "viewers.youtube",
    "subs.twitch",
    "subs.youtube",
];

/// A slot's value meaning the engine provides it itself. Never valid for `chat.*`.
pub const ENGINE: &str = "engine";
/// A slot's value meaning nobody provides it.
pub const OFF: &str = "off";

/// Plugins that were renamed, `(old id, new id)`. The old id is accepted wherever an id is
/// looked up (saved provider slots, `[plugins.<id>]` grants, `plugin://` URLs, tokens) and
/// the new one is written back. duplexchat became chatwright in its 2.0.0; the alias is for
/// one release, so drop the entry after that.
pub const RENAMED: &[(&str, &str)] = &[("duplexchat", "chatwright")];

/// The id a plugin goes by now: `chatwright` for `duplexchat` ([`RENAMED`]), anything else
/// as it is.
pub fn canonical_plugin_id(id: &str) -> &str {
    RENAMED
        .iter()
        .find(|(old, _)| *old == id)
        .map_or(id, |(_, new)| new)
}

/// The id a plugin had before its rename, if it was renamed: `duplexchat` for `chatwright`.
pub fn legacy_plugin_id(id: &str) -> Option<&'static str> {
    RENAMED
        .iter()
        .find(|(_, new)| *new == id)
        .map(|(old, _)| *old)
}

/// Whether `a` and `b` name the same plugin, once renames are followed.
pub fn same_plugin(a: &str, b: &str) -> bool {
    canonical_plugin_id(a) == canonical_plugin_id(b)
}

/// `[plugins.<id>]` entries under the id the plugin goes by now. An entry under an old id
/// moves to the new one, unless the new one has its own (that one wins).
pub fn canonical_configs(
    configs: BTreeMap<String, PluginConfig>,
) -> BTreeMap<String, PluginConfig> {
    let mut out = BTreeMap::new();
    let mut legacy = Vec::new();
    for (id, c) in configs {
        if canonical_plugin_id(&id) == id {
            out.insert(id, c);
        } else {
            legacy.push((canonical_plugin_id(&id).to_string(), c));
        }
    }
    for (id, c) in legacy {
        out.entry(id).or_insert(c);
    }
    out
}

/// Whether `s` is a plugin id: `[a-z0-9][a-z0-9-]*`, at most 40, not `engine` or `off`.
pub fn valid_id(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 40
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        && s != ENGINE
        && s != OFF
}

/// Whether `s` is a scope a plugin may ask for.
pub fn valid_scope(s: &str) -> bool {
    SCOPES.contains(&s)
}

fn valid_item_id(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 40
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-' || *c == b'.')
}

fn valid_path(s: &str) -> bool {
    s.starts_with('/') && s.len() <= 200 && !s.chars().any(|c| c.is_whitespace() || c == '#')
}

/// `MAJOR.MINOR.PATCH`, no leading zeros, with an optional `-pre` or `+build` tail.
fn valid_semver(s: &str) -> bool {
    let (core, tail) = match s.find(['-', '+']) {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.bytes().all(|b| b.is_ascii_digit())
                && (p.len() == 1 || !p.starts_with('0'))
        })
        && tail.is_none_or(|t| {
            !t.is_empty()
                && t.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"+.-".contains(&b))
        })
}

/// A plugin's `castwright-plugin.toml`. Unknown keys are ignored with a warning, so a
/// manifest written for a later v1 still loads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub api: String,
    #[serde(default = "process")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub licence: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub homepage: Option<String>,
    pub permissions: Vec<String>,
    /// How the engine starts it. Without it the plugin is attach-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<Run>,
    #[serde(default)]
    pub provides: Provides,
}

fn process() -> String {
    "process".into()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Run {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Provides {
    #[serde(default)]
    pub sources: Vec<SourceEntry>,
    #[serde(default)]
    pub docks: Vec<DockEntry>,
    #[serde(default)]
    pub actions: Vec<ActionEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceEntry {
    pub id: String,
    pub name: String,
    pub path: String,
    /// Its default size, `[width, height]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<[u32; 2]>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DockEntry {
    pub id: String,
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionEntry {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// A JSON Schema file for its params, relative to the plugin's folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<String>,
}

/// How a plugin runs: started by the engine, or already running and connecting itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    Managed,
    Attached,
}

impl Manifest {
    pub fn mode(&self) -> Mode {
        if self.run.is_some() {
            Mode::Managed
        } else {
            Mode::Attached
        }
    }

    /// Everything wrong with it, for a person to read. Empty when it's good.
    pub fn problems(&self) -> Vec<String> {
        let mut p = Vec::new();
        if !valid_id(&self.id) {
            p.push(format!(
                "`id` \"{}\" must be [a-z0-9][a-z0-9-]*, at most 40 characters, and not \
                 `engine` or `off`",
                clip(&self.id)
            ));
        }
        if self.name.is_empty() || self.name.chars().count() > 60 {
            p.push("`name` must be 1–60 characters".into());
        }
        if !valid_semver(&self.version) {
            p.push(format!(
                "`version` \"{}\" isn't semver (like 1.4.0)",
                clip(&self.version)
            ));
        }
        if !API_MAJORS.contains(&self.api.as_str()) {
            p.push(format!(
                "`api` must be {}",
                API_MAJORS
                    .iter()
                    .map(|m| format!("\"{m}\""))
                    .collect::<Vec<_>>()
                    .join(" or ")
            ));
        }
        if self.kind != "process" {
            p.push(format!(
                "`kind` \"{}\" isn't one this engine runs; v1 has only \"process\"",
                clip(&self.kind)
            ));
        }
        if self
            .description
            .as_ref()
            .is_some_and(|d| d.chars().count() > 300)
        {
            p.push("`description` must be at most 300 characters".into());
        }
        if self
            .licence
            .as_ref()
            .is_some_and(|l| l.is_empty() || l.chars().count() > 100)
        {
            p.push("`licence` must be 1–100 characters (an SPDX expression)".into());
        }
        if let Some(h) = &self.homepage
            && !(h.starts_with("https://") || h.starts_with("http://"))
        {
            p.push("`homepage` must be an http(s) URL".into());
        }
        let mut seen = BTreeSet::new();
        for s in &self.permissions {
            if !valid_scope(s) {
                p.push(format!(
                    "`permissions` has \"{}\", which isn't a scope a plugin can ask for",
                    clip(s)
                ));
            } else if !seen.insert(s.as_str()) {
                p.push(format!("`permissions` lists \"{s}\" twice"));
            }
        }
        if let Some(run) = &self.run {
            if run.command.is_empty() {
                p.push("`run.command` is empty".into());
            }
            if let Some(h) = &run.health
                && !valid_path(h)
            {
                p.push("`run.health` must be a path starting with /".into());
            }
        }
        let pv = &self.provides;
        let items = pv
            .sources
            .iter()
            .map(|s| ("sources", &s.id, &s.name, Some(&s.path)))
            .chain(
                pv.docks
                    .iter()
                    .map(|d| ("docks", &d.id, &d.name, Some(&d.path))),
            )
            .chain(pv.actions.iter().map(|a| ("actions", &a.id, &a.name, None)));
        let mut ids = BTreeSet::new();
        for (list, id, name, path) in items {
            if !valid_item_id(id) {
                p.push(format!(
                    "`provides.{list}` id \"{}\" must be [a-z0-9][a-z0-9.-]*, at most 40",
                    clip(id)
                ));
            } else if !ids.insert((list, id.as_str())) {
                p.push(format!("`provides.{list}` has id \"{id}\" twice"));
            }
            if name.is_empty() || name.chars().count() > 60 {
                p.push(format!(
                    "`provides.{list}` \"{id}\": `name` must be 1–60 characters"
                ));
            }
            if let Some(path) = path
                && !valid_path(path)
            {
                p.push(format!(
                    "`provides.{list}` \"{id}\": `path` must start with / and have no spaces or #"
                ));
            }
        }
        for s in &pv.sources {
            if let Some([w, h]) = s.size
                && !((1..=7680).contains(&w) && (1..=4320).contains(&h))
            {
                p.push(format!(
                    "`provides.sources` \"{}\": `size` must be within [7680, 4320]",
                    s.id
                ));
            }
        }
        for a in &pv.actions {
            if let Some(f) = &a.params
                && (f.starts_with('/') || f.contains('\\') || !f.ends_with(".json"))
            {
                p.push(format!(
                    "`provides.actions` \"{}\": `params` must be a .json file relative to the \
                     plugin's folder",
                    a.id
                ));
            }
        }
        for (list, scope, any) in [
            ("sources", "sources:provide", !pv.sources.is_empty()),
            ("docks", "docks:provide", !pv.docks.is_empty()),
            ("actions", "actions:provide", !pv.actions.is_empty()),
        ] {
            if any && !self.permissions.iter().any(|s| s == scope) {
                p.push(format!(
                    "`provides.{list}` needs \"{scope}\" in `permissions`"
                ));
            }
        }
        p
    }
}

/// A value from a manifest, cut short enough to quote in a reason.
fn clip(s: &str) -> String {
    if s.chars().count() <= 40 {
        s.into()
    } else {
        format!("{}…", s.chars().take(40).collect::<String>())
    }
}

/// A manifest read from text: the manifest and a warning per key it didn't know.
#[derive(Debug, Clone, PartialEq)]
pub struct Parsed {
    pub manifest: Manifest,
    pub warnings: Vec<String>,
}

/// Reads and checks a manifest. `Err` is the reason it's invalid, for a person to read.
pub fn parse(text: &str) -> Result<Parsed, String> {
    let table: toml::Table = text
        .parse()
        .map_err(|e: toml::de::Error| toml_reason(text, &e))?;
    let mut warnings = Vec::new();
    unknown_keys(&table, &mut warnings);
    let manifest: Manifest = table
        .try_into()
        .map_err(|e: toml::de::Error| e.message().trim().to_string())?;
    let problems = manifest.problems();
    match problems.as_slice() {
        [] => Ok(Parsed { manifest, warnings }),
        [one] => Err(one.clone()),
        [first, rest @ ..] => Err(format!("{first} (and {} more)", rest.len())),
    }
}

fn toml_reason(text: &str, e: &toml::de::Error) -> String {
    let line = e
        .span()
        .map(|s| text[..s.start.min(text.len())].matches('\n').count() + 1);
    match line {
        Some(l) => format!("isn't valid TOML at line {l}: {}", e.message().trim()),
        None => format!("isn't valid TOML: {}", e.message().trim()),
    }
}

/// A warning for each key the manifest has that v1 doesn't know.
fn unknown_keys(t: &toml::Table, warnings: &mut Vec<String>) {
    const TOP: &[&str] = &[
        "id",
        "name",
        "version",
        "api",
        "kind",
        "description",
        "licence",
        "homepage",
        "permissions",
        "run",
        "provides",
    ];
    let mut check = |t: &toml::Table, at: &str, known: &[&str]| {
        for k in t.keys().filter(|k| !known.contains(&k.as_str())) {
            warnings.push(format!("unknown key `{at}{}` ignored", clip(k)));
        }
    };
    check(t, "", TOP);
    if let Some(run) = t.get("run").and_then(toml::Value::as_table) {
        check(run, "run.", &["command", "args", "health"]);
    }
    if let Some(pv) = t.get("provides").and_then(toml::Value::as_table) {
        check(pv, "provides.", &["sources", "docks", "actions"]);
        for (list, known) in [
            ("sources", &["id", "name", "path", "size"][..]),
            ("docks", &["id", "name", "path"][..]),
            ("actions", &["id", "name", "description", "params"][..]),
        ] {
            for e in pv
                .get(list)
                .and_then(toml::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(toml::Value::as_table)
            {
                check(e, &format!("provides.{list}[]."), known);
            }
        }
    }
}

/// `[plugins.<id>]` in the engine config.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginConfig {
    pub enabled: bool,
    /// The scopes the person approved. What the plugin holds is this ∩ its manifest.
    pub granted: Vec<String>,
    /// The manifest's `permissions` when the grant was approved: a later manifest asking for
    /// anything outside it needs approval again. Missing (a hand-written entry): `granted`.
    pub asked: Option<Vec<String>>,
    /// An attached plugin's extra token (#233), by its id in the token store.
    pub token: Option<String>,
}

impl PluginConfig {
    /// Reads `[plugins.*]` from the config's extra tables. Bad entries are skipped with a
    /// problem each.
    pub fn from_config(extra: &toml::Table) -> (BTreeMap<String, PluginConfig>, Vec<String>) {
        let mut out = BTreeMap::new();
        let mut problems = Vec::new();
        let Some(v) = extra.get("plugins") else {
            return (out, problems);
        };
        let Some(t) = v.as_table() else {
            problems.push("[plugins] must be a table of [plugins.<id>] tables".into());
            return (out, problems);
        };
        for (id, v) in t {
            let at = format!("[plugins.{}]", clip(id));
            if !valid_id(id) {
                problems.push(format!("{at}: not a plugin id; skipped"));
                continue;
            }
            let Some(t) = v.as_table() else {
                problems.push(format!("{at} must be a table; skipped"));
                continue;
            };
            let mut c = PluginConfig::default();
            match t.get("enabled") {
                None => {}
                Some(toml::Value::Boolean(b)) => c.enabled = *b,
                Some(_) => {
                    problems.push(format!("{at} enabled must be true or false; skipped"));
                    continue;
                }
            }
            let mut ok = true;
            match scope_list(t.get("granted"), &at, "granted", &mut problems) {
                Some(list) => c.granted = list,
                None => ok = false,
            }
            if t.contains_key("asked") {
                match scope_list(t.get("asked"), &at, "asked", &mut problems) {
                    Some(list) => c.asked = Some(list),
                    None => ok = false,
                }
            }
            match t.get("token") {
                None => {}
                Some(toml::Value::String(s)) if !s.is_empty() => c.token = Some(s.clone()),
                Some(_) => {
                    problems.push(format!("{at} token must be a token id"));
                    ok = false;
                }
            }
            if !ok {
                // Half an entry could grant the wrong thing: leave the plugin off instead.
                problems.push(format!("{at}: left off until it's fixed"));
                c.enabled = false;
            }
            for k in t
                .keys()
                .filter(|k| !["enabled", "granted", "asked", "token"].contains(&k.as_str()))
            {
                problems.push(format!("{at}: unknown key `{}` ignored", clip(k)));
            }
            out.insert(id.clone(), c);
        }
        (canonical_configs(out), problems)
    }
}

/// A list of scopes from the config. Unknown scopes are dropped with a problem; a value
/// that isn't a list of strings is `None`.
fn scope_list(
    v: Option<&toml::Value>,
    at: &str,
    key: &str,
    problems: &mut Vec<String>,
) -> Option<Vec<String>> {
    let Some(v) = v else {
        return Some(Vec::new());
    };
    let Some(a) = v.as_array() else {
        problems.push(format!("{at} {key} must be a list of scopes"));
        return None;
    };
    let mut out = Vec::new();
    for s in a {
        match s.as_str() {
            Some(s) if valid_scope(s) => {
                if !out.iter().any(|o| o == s) {
                    out.push(s.to_string());
                }
            }
            Some(s) => problems.push(format!(
                "{at} {key}: \"{}\" isn't a plugin scope; dropped",
                clip(s)
            )),
            None => {
                problems.push(format!("{at} {key} must be a list of scopes"));
                return None;
            }
        }
    }
    Some(out)
}

/// `[providers]`: who provides each slot. Every slot has a value; unset ones take their
/// default (`docs/plugin-api.md` §10).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Providers(BTreeMap<String, String>);

impl Default for Providers {
    fn default() -> Self {
        Self(
            SLOTS
                .iter()
                .map(|s| {
                    let v = if s.starts_with("chat.") {
                        "chatwright"
                    } else {
                        ENGINE
                    };
                    (s.to_string(), v.to_string())
                })
                .collect(),
        )
    }
}

impl Providers {
    /// Reads `[providers]` from the config's extra tables. `chat.twitch = "x"` (a dotted
    /// key) and `"chat.twitch" = "x"` (a quoted one) both work. A bad entry is skipped with
    /// a problem and its slot keeps the default.
    pub fn from_config(extra: &toml::Table) -> (Self, Vec<String>) {
        let mut p = Self::default();
        let mut problems = Vec::new();
        let Some(v) = extra.get("providers") else {
            return (p, problems);
        };
        let Some(t) = v.as_table() else {
            problems.push("[providers] must be a table".into());
            return (p, problems);
        };
        let mut entries = Vec::new();
        for (k, v) in t {
            match v {
                toml::Value::Table(inner) => {
                    for (k2, v2) in inner {
                        entries.push((format!("{k}.{k2}"), v2));
                    }
                }
                v => entries.push((k.clone(), v)),
            }
        }
        for (slot, v) in entries {
            if let Err(why) = p.set_saved(&slot, v.as_str().unwrap_or("")) {
                problems.push(format!("[providers] {why}; the default stays"));
            }
        }
        (p, problems)
    }

    /// Sets one slot. `Err` says why not.
    pub fn set(&mut self, slot: &str, value: &str) -> Result<(), String> {
        if !SLOTS.contains(&slot) {
            return Err(format!("`{}` isn't a provider slot", clip(slot)));
        }
        if value == ENGINE && slot.starts_with("chat.") {
            return Err(format!(
                "{slot}: the engine doesn't read chat; use a plugin id or \"off\""
            ));
        }
        if value != ENGINE && value != OFF && !valid_id(value) {
            return Err(format!(
                "{slot}: \"{}\" must be \"engine\", \"off\" or a plugin id",
                clip(value)
            ));
        }
        self.0.insert(slot.into(), value.into());
        Ok(())
    }

    /// Sets one slot from saved state (`[providers]`, `providers.json`): a renamed
    /// plugin's old id is kept as its new one ([`RENAMED`]), so the next save writes that.
    pub fn set_saved(&mut self, slot: &str, value: &str) -> Result<(), String> {
        self.set(slot, canonical_plugin_id(value))
    }

    pub fn get(&self, slot: &str) -> Option<&str> {
        self.0.get(slot).map(String::as_str)
    }

    /// Every slot and who provides it.
    pub fn slots(&self) -> &BTreeMap<String, String> {
        &self.0
    }

    /// Whether `from` is the selected provider for `slot`. `off` takes no one, and nothing
    /// falls back to another producer (#238).
    pub fn accepts(&self, slot: &str, from: Producer) -> bool {
        match (self.get(slot), from) {
            (Some(v), Producer::Engine) => v == ENGINE,
            (Some(v), Producer::Plugin(id)) => same_plugin(v, id),
            (None, _) => false,
        }
    }

    /// The slot a data key is the count for: `viewers.<platform>` and `subs.<platform>` are
    /// their own slots. `None` for any other key.
    pub fn count_slot(key: &str) -> Option<&'static str> {
        SLOTS
            .iter()
            .find(|s| (s.starts_with("viewers.") || s.starts_with("subs.")) && **s == key)
            .copied()
    }

    /// The slots plugin `id` is selected for.
    pub fn providing(&self, id: &str) -> Vec<&str> {
        self.0
            .iter()
            .filter(|(_, v)| same_plugin(v, id))
            .map(|(k, _)| k.as_str())
            .collect()
    }
}

/// Who produced a chat message, a stream event or a count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Producer<'a> {
    /// The engine's own clients (EventSub, YouTube's API, the count pollers).
    Engine,
    /// A plugin, by id.
    Plugin(&'a str),
}

/// A plugin's lifecycle state (`docs/plugin-api.md` §5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum State {
    Found,
    Invalid,
    NeedsApproval,
    Enabled,
    Starting,
    Running,
    Degraded,
    Crashed,
    Backoff,
    Failed,
    Stopped,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Found => "found",
            State::Invalid => "invalid",
            State::NeedsApproval => "needs-approval",
            State::Enabled => "enabled",
            State::Starting => "starting",
            State::Running => "running",
            State::Degraded => "degraded",
            State::Crashed => "crashed",
            State::Backoff => "backoff",
            State::Failed => "failed",
            State::Stopped => "stopped",
        }
    }

    /// A state discovery decides, as opposed to one the supervisor moves a plugin through.
    fn is_discovered(self) -> bool {
        matches!(
            self,
            State::Found | State::Invalid | State::NeedsApproval | State::Enabled
        )
    }
}

/// One plugin the engine knows: a folder in the plugins folder with a manifest.
#[derive(Debug, Clone, PartialEq)]
pub struct Plugin {
    /// The manifest's id, or the folder's name when the manifest can't be read.
    pub id: String,
    pub dir: PathBuf,
    /// `None` when it's invalid.
    pub manifest: Option<Manifest>,
    pub state: State,
    /// Why it's in this state, for a person. Never a token or chat text.
    pub reason: Option<String>,
    pub since: SystemTime,
    /// What it holds: the approved grant ∩ its manifest, in the manifest's order.
    pub granted: Vec<String>,
    /// An attached plugin's token id, from the config.
    pub token: Option<String>,
    /// Keys the manifest has that v1 doesn't know.
    pub warnings: Vec<String>,
}

impl Plugin {
    pub fn mode(&self) -> Option<Mode> {
        self.manifest.as_ref().map(Manifest::mode)
    }

    /// One entry of `plugins.list` (`plugins-admin.schema.json#/$defs/plugin`).
    pub fn to_json(&self, providers: &Providers) -> Value {
        let since = self
            .since
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut v = json!({
            "id": self.id,
            "state": self.state.as_str(),
            "since": crate::stream_events::rfc3339(since),
        });
        if let Some(r) = &self.reason {
            v["reason"] = r.as_str().into();
        }
        if !self.warnings.is_empty() {
            v["warnings"] = json!(self.warnings);
        }
        let Some(m) = &self.manifest else {
            return v;
        };
        v["name"] = m.name.as_str().into();
        v["version"] = m.version.as_str().into();
        for (k, f) in [
            ("licence", &m.licence),
            ("homepage", &m.homepage),
            ("description", &m.description),
        ] {
            if let Some(s) = f {
                v[k] = s.as_str().into();
            }
        }
        v["mode"] = json!(m.mode());
        v["permissions"] = json!(m.permissions);
        v["granted"] = json!(self.granted);
        v["providing"] = json!(providers.providing(&self.id));
        // What it offers *right now*: filled in from its `plugin.hello` (#235/#236).
        v["provides"] = json!({});
        v
    }
}

/// A plugin whose state or reason changed in a rescan: a `plugin.state` event's data.
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    pub id: String,
    pub state: State,
    pub reason: Option<String>,
    pub since: SystemTime,
}

impl Change {
    pub fn to_json(&self) -> Value {
        let since = self
            .since
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut v = json!({
            "id": self.id,
            "state": self.state.as_str(),
            "since": crate::stream_events::rfc3339(since),
        });
        if let Some(r) = &self.reason {
            v["reason"] = r.as_str().into();
        }
        v
    }
}

/// Reads the plugins folder: one [`Plugin`] per subfolder with a manifest, sorted by
/// folder name. A folder that's missing or unreadable is no plugins, never an error.
pub fn discover(dir: &Path, configs: &BTreeMap<String, PluginConfig>) -> Vec<Plugin> {
    let now = SystemTime::now();
    let mut folders: Vec<(String, PathBuf)> = match std::fs::read_dir(dir) {
        Ok(rd) => rd
            .filter_map(Result::ok)
            .filter(|e| e.path().is_dir())
            .filter_map(|e| Some((e.file_name().into_string().ok()?, e.path())))
            .filter(|(name, _)| !name.starts_with('.'))
            .collect(),
        Err(_) => Vec::new(),
    };
    folders.sort();

    // Read every manifest first: an id two folders claim makes both invalid.
    let read: Vec<(String, PathBuf, Result<Parsed, String>)> = folders
        .into_iter()
        .filter_map(|(name, path)| {
            let file = path.join(MANIFEST);
            let meta = std::fs::metadata(&file).ok().filter(|m| m.is_file())?;
            let parsed = if meta.len() > MAX_MANIFEST {
                Err(format!("is bigger than {} KiB", MAX_MANIFEST / 1024))
            } else {
                std::fs::read_to_string(&file)
                    .map_err(|e| format!("can't be read: {}", e.kind()))
                    .and_then(|text| parse(&text))
            };
            Some((name, path, parsed))
        })
        .collect();
    let mut claims: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (name, _, parsed) in &read {
        if let Ok(p) = parsed {
            claims
                .entry(canonical_plugin_id(&p.manifest.id))
                .or_default()
                .push(name);
        }
    }

    let mut out = Vec::new();
    for (name, path, parsed) in &read {
        let invalid = |reason: String, warnings: Vec<String>| Plugin {
            id: name.clone(),
            dir: path.clone(),
            manifest: None,
            state: State::Invalid,
            reason: Some(format!("{MANIFEST}: {reason}")),
            since: now,
            granted: Vec::new(),
            token: None,
            warnings,
        };
        let p = match parsed {
            Err(why) => {
                out.push(invalid(why.clone(), Vec::new()));
                continue;
            }
            Ok(p) => p,
        };
        let id = &p.manifest.id;
        let folders = &claims[canonical_plugin_id(id)];
        if folders.len() > 1 {
            out.push(invalid(
                format!(
                    "id `{id}` is claimed by more than one folder ({})",
                    folders.join(", ")
                ),
                p.warnings.clone(),
            ));
            continue;
        }
        // A renamed plugin may stay in its old folder (`plugins/duplexchat/` holding
        // chatwright): an upgrade in place doesn't move folders.
        if id != name && id != canonical_plugin_id(name) {
            out.push(invalid(
                format!(
                    "the folder is `{}` but the id is `{id}`; they must match",
                    clip(name)
                ),
                p.warnings.clone(),
            ));
            continue;
        }
        out.push(decide(
            p.manifest.clone(),
            p.warnings.clone(),
            path.clone(),
            configs
                .get(canonical_plugin_id(id))
                .or_else(|| configs.get(id.as_str())),
            now,
        ));
    }
    out
}

/// A good manifest's state, from what the config says about it.
fn decide(
    m: Manifest,
    warnings: Vec<String>,
    dir: PathBuf,
    config: Option<&PluginConfig>,
    now: SystemTime,
) -> Plugin {
    let empty = PluginConfig::default();
    let c = config.unwrap_or(&empty);
    let granted: Vec<String> = m
        .permissions
        .iter()
        .filter(|s| c.granted.contains(s))
        .cloned()
        .collect();
    let approved = c.asked.as_ref().unwrap_or(&c.granted);
    let new: Vec<&str> = m
        .permissions
        .iter()
        .filter(|s| !approved.contains(s))
        .map(String::as_str)
        .collect();
    let (state, reason) = if !c.enabled {
        (State::Found, None)
    } else if !new.is_empty() {
        (
            State::NeedsApproval,
            Some(format!(
                "version {} asks for {} that wasn't approved",
                clip(&m.version),
                new.iter()
                    .map(|s| format!("`{s}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        )
    } else if m.mode() == Mode::Attached && c.token.is_none() {
        (
            State::Enabled,
            Some("attached, with no token yet: make one in the plugin manager".into()),
        )
    } else {
        (State::Enabled, None)
    };
    Plugin {
        id: m.id.clone(),
        dir,
        state,
        reason,
        since: now,
        granted,
        token: c.token.clone(),
        warnings,
        manifest: Some(m),
    }
}

/// Every plugin the engine knows, the config that decides their states, and the provider
/// slots. The engine keeps one, shared with the API (and with the supervisor, #235).
#[derive(Debug, Clone)]
pub struct Registry {
    dir: Option<PathBuf>,
    configs: BTreeMap<String, PluginConfig>,
    providers: Providers,
    plugins: Vec<Plugin>,
}

impl Registry {
    /// Scans `dir` (no folder: no plugins) with the config's `[plugins.*]` and
    /// `[providers]`.
    pub fn new(
        dir: Option<PathBuf>,
        configs: BTreeMap<String, PluginConfig>,
        providers: Providers,
    ) -> Self {
        let mut r = Self {
            dir,
            configs: canonical_configs(configs),
            providers,
            plugins: Vec::new(),
        };
        r.plugins = r.scan();
        r
    }

    /// From the engine config's extra tables, with the problems found reading them.
    pub fn from_config(dir: Option<PathBuf>, extra: &toml::Table) -> (Self, Vec<String>) {
        let (configs, mut problems) = PluginConfig::from_config(extra);
        let (providers, p) = Providers::from_config(extra);
        problems.extend(p);
        (Self::new(dir, configs, providers), problems)
    }

    fn scan(&self) -> Vec<Plugin> {
        match &self.dir {
            Some(d) => discover(d, &self.configs),
            None => Vec::new(),
        }
    }

    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    pub fn plugins(&self) -> &[Plugin] {
        &self.plugins
    }

    /// The plugin called `id`, or failing that the one it was renamed to or from
    /// ([`RENAMED`]): `duplexchat` finds chatwright, and the other way round.
    pub fn get(&self, id: &str) -> Option<&Plugin> {
        self.plugins
            .iter()
            .find(|p| p.id == id)
            .or_else(|| self.plugins.iter().find(|p| same_plugin(&p.id, id)))
    }

    pub fn providers(&self) -> &Providers {
        &self.providers
    }

    /// Replaces the provider slots (`providers.set`, #238).
    pub fn set_providers(&mut self, providers: Providers) {
        self.providers = providers;
    }

    /// `[plugins.<id>]`, kept under the id the plugin goes by now ([`RENAMED`]).
    pub fn config(&self, id: &str) -> Option<&PluginConfig> {
        self.configs.get(canonical_plugin_id(id))
    }

    /// Every `[plugins.<id>]` entry, as the config and `plugins.*` changes left them.
    pub fn configs(&self) -> &BTreeMap<String, PluginConfig> {
        &self.configs
    }

    /// Replaces one plugin's config (`plugins.enable`, `disable`, `grant`, #236) and reads
    /// the folder again, so its state follows. Returns what changed, like [`Self::rescan`].
    pub fn configure(&mut self, id: &str, config: PluginConfig) -> Vec<Change> {
        self.configs
            .insert(canonical_plugin_id(id).to_string(), config);
        self.rescan()
    }

    /// Reads the folder again. A plugin whose state and reason come out the same keeps its
    /// `since`. One the supervisor has moved on (running, backoff, …) keeps that state as
    /// long as it's still enabled with the same manifest and grant. Returns what changed,
    /// for `plugin.state` events.
    pub fn rescan(&mut self) -> Vec<Change> {
        let fresh = self.scan();
        let mut changes = Vec::new();
        let mut next = Vec::with_capacity(fresh.len());
        for mut p in fresh {
            if let Some(old) = self.plugins.iter().find(|o| o.dir == p.dir && o.id == p.id) {
                let same_plugin =
                    old.manifest == p.manifest && old.granted == p.granted && old.token == p.token;
                if same_plugin && p.state == State::Enabled && !old.state.is_discovered() {
                    p.state = old.state;
                    p.reason = old.reason.clone();
                }
                if old.state == p.state && old.reason == p.reason {
                    p.since = old.since;
                    next.push(p);
                    continue;
                }
            }
            changes.push(Change {
                id: p.id.clone(),
                state: p.state,
                reason: p.reason.clone(),
                since: p.since,
            });
            next.push(p);
        }
        self.plugins = next;
        changes
    }

    /// Moves a plugin to `state`, for the supervisor (#235). `None` when there's no such
    /// plugin or nothing changed; otherwise the `plugin.state` event's data.
    pub fn set_state(&mut self, id: &str, state: State, reason: Option<String>) -> Option<Change> {
        let i = self
            .plugins
            .iter()
            .position(|p| p.id == id)
            .or_else(|| self.plugins.iter().position(|p| same_plugin(&p.id, id)))?;
        let p = &mut self.plugins[i];
        if p.state == state && p.reason == reason {
            return None;
        }
        p.state = state;
        p.reason = reason;
        p.since = SystemTime::now();
        Some(Change {
            id: p.id.clone(),
            state,
            reason: p.reason.clone(),
            since: p.since,
        })
    }

    /// `plugins.list`'s result (`plugins-admin.schema.json#/$defs/list-result`).
    pub fn list_json(&self) -> Value {
        json!({
            "plugins": self.plugins.iter().map(|p| p.to_json(&self.providers)).collect::<Vec<_>>(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DUPLEXCHAT: &str = r#"
id = "duplexchat"
name = "duplexchat"
version = "1.4.0"
api = "1"
licence = "MIT"
homepage = "https://github.com/castwright/duplexchat"
permissions = ["chat:publish", "events:publish:twitch", "state:read", "actions:provide",
               "sources:provide", "docks:provide"]

[run]
command = "duplexchat"
args = ["--castwright"]
health = "/healthz"

[provides]
sources = [{ id = "overlay", name = "Chat overlay", path = "/overlay", size = [450, 700] }]
docks = [{ id = "dock", name = "Chat", path = "/dock" }]
actions = [{ id = "chat.send", name = "Send to chat", params = "schemas/chat-send.json" }]
"#;

    fn write(dir: &Path, folder: &str, text: &str) {
        let d = dir.join(folder);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(MANIFEST), text).unwrap();
    }

    fn tmp(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("castwright-plugins-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn config(toml: &str) -> BTreeMap<String, PluginConfig> {
        let (c, problems) = PluginConfig::from_config(&toml.parse().unwrap());
        assert!(problems.is_empty(), "{problems:?}");
        c
    }

    #[test]
    fn a_good_manifest_parses() {
        let p = parse(DUPLEXCHAT).unwrap();
        assert!(p.warnings.is_empty());
        assert_eq!(p.manifest.id, "duplexchat");
        assert_eq!(p.manifest.kind, "process");
        assert_eq!(p.manifest.mode(), Mode::Managed);
        assert_eq!(p.manifest.provides.sources[0].size, Some([450, 700]));
    }

    #[test]
    fn unknown_keys_are_warnings_not_errors() {
        let text = DUPLEXCHAT.replace("[run]", "colour = \"red\"\n[run]\nretries = 3");
        let p = parse(&text).unwrap();
        assert_eq!(
            p.warnings,
            [
                "unknown key `colour` ignored",
                "unknown key `run.retries` ignored"
            ]
        );
        // `future` lands inside [provides], the last table.
        let p = parse(&format!("{DUPLEXCHAT}\nfuture = 1\n")).unwrap();
        assert_eq!(p.warnings, ["unknown key `provides.future` ignored"]);
    }

    #[test]
    fn bad_manifests_say_why() {
        let cases: &[(&str, &str)] = &[
            ("id = 'x'", "missing field"),
            ("not toml [", "isn't valid TOML at line 1"),
        ];
        for (text, want) in cases {
            let e = parse(text).unwrap_err();
            assert!(e.contains(want), "{text}: {e}");
        }
        let swaps: &[(&str, &str, &str)] = &[
            ("api = \"1\"", "api = \"2\"", "`api` must be \"1\""),
            (
                "id = \"duplexchat\"",
                "id = \"Duplex Chat\"",
                "`id` \"Duplex Chat\"",
            ),
            (
                "id = \"duplexchat\"",
                "id = \"engine\"",
                "not `engine` or `off`",
            ),
            ("version = \"1.4.0\"", "version = \"1.4\"", "isn't semver"),
            (
                "\"state:read\",",
                "\"admin\",",
                "\"admin\", which isn't a scope",
            ),
            (
                "\"docks:provide\"",
                "\"state:read\"",
                "lists \"state:read\" twice",
            ),
            (
                "api = \"1\"",
                "api = \"1\"\nkind = \"wasm\"",
                "`kind` \"wasm\"",
            ),
            (
                "health = \"/healthz\"",
                "health = \"healthz\"",
                "`run.health`",
            ),
            ("[450, 700]", "[450, 9000]", "`size` must be within"),
            ("\"sources:provide\",", "", "needs \"sources:provide\""),
            ("homepage = \"https://", "homepage = \"ftp://", "`homepage`"),
            (
                "schemas/chat-send.json",
                "/etc/passwd.json",
                "`params` must be",
            ),
        ];
        for (from, to, want) in swaps {
            assert!(DUPLEXCHAT.contains(from), "{from}");
            let e = parse(&DUPLEXCHAT.replacen(from, to, 1)).unwrap_err();
            assert!(e.contains(want), "{to}: {e}");
        }
        // More than one problem: the first, and how many more.
        let e = parse(
            &DUPLEXCHAT
                .replace("1.4.0", "x")
                .replace("api = \"1\"", "api = \"9\""),
        )
        .unwrap_err();
        assert!(e.ends_with("(and 1 more)"), "{e}");
    }

    #[test]
    fn semver() {
        for ok in ["0.0.0", "1.4.0", "10.20.30", "1.0.0-rc.1", "1.0.0+build.5"] {
            assert!(valid_semver(ok), "{ok}");
        }
        for bad in ["1.4", "01.0.0", "1.0.0-", "a.b.c", "1.0.0.0", ""] {
            assert!(!valid_semver(bad), "{bad}");
        }
    }

    #[test]
    fn discovery_finds_states() {
        let dir = tmp("discover");
        write(&dir, "duplexchat", DUPLEXCHAT);
        write(
            &dir,
            "attach",
            "id = 'attach'\nname = 'A'\nversion = '0.1.0'\napi = '1'\npermissions = []\n",
        );
        write(&dir, "broken", "id = ");
        // No manifest: ignored. A stray file: ignored.
        std::fs::create_dir_all(dir.join("empty")).unwrap();
        std::fs::write(dir.join("README"), "hi").unwrap();

        let configs = config(
            r#"
            [plugins.duplexchat]
            enabled = true
            granted = ["chat:publish", "state:read", "actions:provide", "sources:provide",
                       "docks:provide", "live:control"]
            asked = ["chat:publish", "events:publish:twitch", "state:read", "actions:provide",
                     "sources:provide", "docks:provide"]
            [plugins.attach]
            enabled = true
            "#,
        );
        let ps = discover(&dir, &configs);
        let ids: Vec<_> = ps.iter().map(|p| (p.id.as_str(), p.state)).collect();
        assert_eq!(
            ids,
            [
                ("attach", State::Enabled),
                ("broken", State::Invalid),
                ("duplexchat", State::Enabled)
            ]
        );
        // The grant is what was approved ∩ the manifest: no live:control, no twitch events.
        assert_eq!(
            ps[2].granted,
            [
                "chat:publish",
                "state:read",
                "actions:provide",
                "sources:provide",
                "docks:provide"
            ]
        );
        assert!(ps[0].reason.as_deref().unwrap().contains("no token yet"));
        assert!(ps[1].reason.as_deref().unwrap().starts_with(MANIFEST));
        assert_eq!(ps[0].mode(), Some(Mode::Attached));

        // Not in the config: found, holding nothing.
        let ps = discover(&dir, &BTreeMap::new());
        assert_eq!(ps[2].state, State::Found);
        assert!(ps[2].granted.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_folder_is_no_plugins() {
        assert!(
            discover(
                Path::new("/nonexistent/castwright/plugins"),
                &BTreeMap::new()
            )
            .is_empty()
        );
        assert!(
            Registry::new(None, BTreeMap::new(), Providers::default())
                .plugins()
                .is_empty()
        );
    }

    #[test]
    fn ids_that_clash_are_both_invalid() {
        let dir = tmp("clash");
        write(&dir, "duplexchat", DUPLEXCHAT);
        write(&dir, "copy", DUPLEXCHAT);
        let ps = discover(&dir, &BTreeMap::new());
        assert_eq!(ps.len(), 2);
        for p in &ps {
            assert_eq!(p.state, State::Invalid, "{}", p.id);
            assert!(
                p.reason
                    .as_deref()
                    .unwrap()
                    .contains("claimed by more than one folder (copy, duplexchat)"),
                "{:?}",
                p.reason
            );
        }
        // A folder named differently from its id, alone: invalid too.
        std::fs::remove_dir_all(dir.join("duplexchat")).unwrap();
        let ps = discover(&dir, &BTreeMap::new());
        assert!(ps[0].reason.as_deref().unwrap().contains("they must match"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_version_that_asks_for_more_needs_approval() {
        let dir = tmp("approval");
        write(&dir, "duplexchat", DUPLEXCHAT);
        let (configs, _) = PluginConfig::from_config(
            &r#"
            [plugins.duplexchat]
            enabled = true
            granted = ["chat:publish", "state:read", "actions:provide", "sources:provide",
                       "docks:provide"]
            asked = ["chat:publish", "events:publish:twitch", "state:read", "actions:provide",
                     "sources:provide", "docks:provide"]
            "#
            .parse()
            .unwrap(),
        );
        let mut r = Registry::new(Some(dir.clone()), configs, Providers::default());
        assert_eq!(r.get("duplexchat").unwrap().state, State::Enabled);
        let since = r.get("duplexchat").unwrap().since;

        // The supervisor has it running; a rescan with nothing new keeps that.
        r.set_state("duplexchat", State::Running, None).unwrap();
        assert!(r.rescan().is_empty());
        assert_eq!(r.get("duplexchat").unwrap().state, State::Running);

        // 1.5.0 asks for data:write:own too: needs approval, and stays off.
        write(
            &dir,
            "duplexchat",
            &DUPLEXCHAT
                .replace("1.4.0", "1.5.0")
                .replace("\"state:read\",", "\"state:read\", \"data:write:own\","),
        );
        let changes = r.rescan();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].state, State::NeedsApproval);
        let p = r.get("duplexchat").unwrap();
        assert_eq!(p.state, State::NeedsApproval);
        assert_eq!(
            p.reason.as_deref(),
            Some("version 1.5.0 asks for `data:write:own` that wasn't approved")
        );
        assert!(p.since >= since);
        // The old grant still stands; the new scope isn't in it.
        assert!(!p.granted.iter().any(|s| s == "data:write:own"));
        let j = changes[0].to_json();
        assert_eq!(j["state"], "needs-approval");

        // 1.6.0 asks for less: no approval needed, the grant just shrinks.
        write(
            &dir,
            "duplexchat",
            &DUPLEXCHAT
                .replace("1.4.0", "1.6.0")
                .replace("\"chat:publish\", ", ""),
        );
        r.rescan();
        let p = r.get("duplexchat").unwrap();
        assert_eq!(p.state, State::Enabled);
        assert!(!p.granted.iter().any(|s| s == "chat:publish"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn without_asked_the_grant_is_the_ceiling() {
        let dir = tmp("noasked");
        write(&dir, "duplexchat", DUPLEXCHAT);
        let configs = config(
            "[plugins.duplexchat]\nenabled = true\ngranted = ['chat:publish', 'state:read']\n",
        );
        let ps = discover(&dir, &configs);
        assert_eq!(ps[0].state, State::NeedsApproval);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plugin_config_is_lenient() {
        let (c, problems) = PluginConfig::from_config(
            &r#"
            [plugins.good]
            enabled = true
            granted = ["state:read", "admin", "state:read"]
            token = "good-token"
            [plugins.bad]
            enabled = true
            granted = "state:read"
            [plugins."Not An Id"]
            enabled = true
            [plugins.odd]
            colour = 1
            "#
            .parse()
            .unwrap(),
        );
        assert_eq!(c["good"].granted, ["state:read"]);
        assert_eq!(c["good"].token.as_deref(), Some("good-token"));
        assert!(!c["bad"].enabled, "a broken entry stays off");
        assert!(!c.contains_key("Not An Id"));
        assert!(c.contains_key("odd"));
        let joined = problems.join("\n");
        for want in [
            "\"admin\" isn't a plugin scope",
            "[plugins.bad] granted must be a list",
            "[plugins.bad]: left off",
            "[plugins.Not An Id]: not a plugin id",
            "[plugins.odd]: unknown key `colour`",
        ] {
            assert!(joined.contains(want), "{want}\n{joined}");
        }
    }

    #[test]
    fn providers_default_and_parse() {
        let (p, problems) = Providers::from_config(&toml::Table::new());
        assert!(problems.is_empty());
        assert!(p.accepts("events.twitch", Producer::Engine));
        assert!(!p.accepts("events.twitch", Producer::Plugin("duplexchat")));
        assert!(p.accepts("chat.youtube", Producer::Plugin("duplexchat")));
        assert!(!p.accepts("chat.youtube", Producer::Engine));
        assert!(!p.accepts("nope", Producer::Engine));
        assert_eq!(
            Providers::count_slot("viewers.youtube"),
            Some("viewers.youtube")
        );
        assert_eq!(Providers::count_slot("subs.twitch"), Some("subs.twitch"));
        assert_eq!(Providers::count_slot("viewers.total"), None);
        assert_eq!(Providers::count_slot("chat.twitch"), None);
        assert_eq!(p.get("chat.twitch"), Some("chatwright"));
        assert_eq!(p.get("events.youtube"), Some(ENGINE));
        assert_eq!(p.slots().len(), SLOTS.len());

        let (p, problems) = Providers::from_config(
            &r#"
            [providers]
            chat.twitch = "off"
            events.youtube = "duplexchat"
            "viewers.youtube" = "duplexchat"
            chat.youtube = "engine"
            likes.twitch = "x"
            subs.twitch = "Bad Id"
            "#
            .parse()
            .unwrap(),
        );
        assert_eq!(p.get("chat.twitch"), Some(OFF));
        // Saved as duplexchat, kept as chatwright (its new id).
        assert_eq!(p.get("events.youtube"), Some("chatwright"));
        assert_eq!(p.get("viewers.youtube"), Some("chatwright"));
        assert_eq!(
            p.get("chat.youtube"),
            Some("chatwright"),
            "engine refused for chat"
        );
        assert_eq!(p.get("subs.twitch"), Some(ENGINE));
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert_eq!(
            p.providing("duplexchat"),
            ["chat.youtube", "events.youtube", "viewers.youtube"]
        );
    }

    /// chatwright 2.0 upgraded in place: its manifest says `chatwright`, its folder is still
    /// `plugins/duplexchat/`, and its grant is still `[plugins.duplexchat]`.
    #[test]
    fn a_renamed_plugin_in_its_old_folder_scans_with_its_old_grant() {
        let dir = tmp("renamed");
        let chatwright = DUPLEXCHAT.replace("\"duplexchat\"", "\"chatwright\"");
        write(&dir, "duplexchat", &chatwright);
        let configs = config(
            r#"
            [plugins.duplexchat]
            enabled = true
            granted = ["chat:publish", "events:publish:twitch", "state:read", "actions:provide",
                       "sources:provide", "docks:provide"]
            "#,
        );
        assert!(configs.contains_key("chatwright"), "kept under the new id");
        assert!(!configs.contains_key("duplexchat"));
        let ps = discover(&dir, &configs);
        assert_eq!(ps.len(), 1);
        assert_eq!(ps[0].id, "chatwright");
        assert_eq!(ps[0].state, State::Enabled, "{:?}", ps[0].reason);
        assert_eq!(ps[0].granted.len(), 6, "no new grant prompt");

        let r = Registry::new(Some(dir.clone()), configs, Providers::default());
        assert_eq!(r.get("duplexchat").unwrap().id, "chatwright");
        assert!(r.config("duplexchat").is_some_and(|c| c.enabled));
        // duplexchat 1.x and chatwright both installed claim the same plugin: both invalid.
        write(&dir, "chatwright", DUPLEXCHAT);
        let ps = discover(&dir, &BTreeMap::new());
        assert_eq!(ps.len(), 2);
        assert!(ps.iter().all(|p| p.state == State::Invalid), "{ps:?}");
        // Only the old folder may hold the new id: `plugins/other/` with chatwright can't,
        // and neither can chatwright's folder hold duplexchat.
        for (folder, text) in [("other", chatwright.as_str()), ("chatwright", DUPLEXCHAT)] {
            let _ = std::fs::remove_dir_all(&dir);
            write(&dir, folder, text);
            let ps = discover(&dir, &BTreeMap::new());
            assert!(
                ps[0].reason.as_deref().unwrap().contains("they must match"),
                "{ps:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_grant_under_the_new_id_wins_over_the_old_one() {
        let c = config(
            r#"
            [plugins.duplexchat]
            enabled = false
            [plugins.chatwright]
            enabled = true
            "#,
        );
        assert_eq!(c.len(), 1);
        assert!(c["chatwright"].enabled);
    }

    #[test]
    fn saved_duplexchat_slots_resolve_to_chatwright() {
        assert_eq!(canonical_plugin_id("duplexchat"), "chatwright");
        assert_eq!(canonical_plugin_id("chatwright"), "chatwright");
        assert_eq!(canonical_plugin_id("echo"), "echo");
        assert_eq!(legacy_plugin_id("chatwright"), Some("duplexchat"));
        let (p, problems) = Providers::from_config(
            &"[providers]\nchat.twitch = \"duplexchat\"\nevents.youtube = \"duplexchat\"\n"
                .parse()
                .unwrap(),
        );
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(p.get("chat.twitch"), Some("chatwright"));
        assert_eq!(p.get("events.youtube"), Some("chatwright"));
        // Either id is the provider: chatwright 2.0, or duplexchat 1.x not yet upgraded.
        assert!(p.accepts("chat.twitch", Producer::Plugin("chatwright")));
        assert!(p.accepts("chat.twitch", Producer::Plugin("duplexchat")));
        assert!(!p.accepts("chat.twitch", Producer::Plugin("echo")));
        assert_eq!(p.providing("duplexchat"), p.providing("chatwright"));
        // The default is chatwright too.
        assert_eq!(Providers::default().get("chat.youtube"), Some("chatwright"));
    }

    #[test]
    fn list_json_shapes() {
        let dir = tmp("json");
        write(&dir, "duplexchat", DUPLEXCHAT);
        write(
            &dir,
            "echo",
            "id = 'echo'\nname='e'\nversion='1.0.0'\napi='2'\npermissions=[]",
        );
        let (r, _) = Registry::from_config(
            Some(dir.clone()),
            &"[plugins.duplexchat]\nenabled = true\ngranted = ['state:read']\nasked = ['chat:publish', 'events:publish:twitch', 'state:read', 'actions:provide', 'sources:provide', 'docks:provide']\n"
                .parse()
                .unwrap(),
        );
        let j = r.list_json();
        let d = &j["plugins"][0];
        assert_eq!(d["id"], "duplexchat");
        assert_eq!(d["state"], "enabled");
        assert_eq!(d["mode"], "managed");
        assert_eq!(d["granted"], json!(["state:read"]));
        assert_eq!(d["providing"], json!(["chat.twitch", "chat.youtube"]));
        let e = &j["plugins"][1];
        assert_eq!(e["state"], "invalid");
        assert_eq!(e["reason"], "castwright-plugin.toml: `api` must be \"1\"");
        assert!(e.get("name").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
