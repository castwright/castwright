// SPDX-License-Identifier: AGPL-3.0-or-later
//! The plugin API spec check (#232): every JSON and TOML example in `docs/plugin-api.md` is
//! validated against the schemas in `schemas/plugin/v1/`, and the Rust `StreamEvent` and
//! `Removal` against `stream-event.schema.json`. The doc's §14 says how blocks are tagged.

use std::path::{Path, PathBuf};

use boon::{Compiler, SchemaIndex, Schemas};
use castwright_core::stream_events::{Amount, Kind, Platform, Removal, StreamEvent, User};
use serde_json::{Value, json};

const BASE: &str =
    "https://raw.githubusercontent.com/castwright/castwright/main/schemas/plugin/v1/";

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn schema_dir() -> PathBuf {
    repo().join("schemas/plugin/v1")
}

fn read_json(p: &Path) -> Value {
    let text = std::fs::read_to_string(p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

fn schema_files() -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(schema_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.ends_with(".schema.json"))
        .collect();
    names.sort();
    names
}

/// Every schema file, loaded and compiled, so `$ref`s between them resolve.
struct Spec {
    schemas: Schemas,
    compiler: Compiler,
    index: Value,
}

impl Spec {
    fn load() -> Spec {
        let mut compiler = Compiler::new();
        compiler.enable_format_assertions();
        for name in schema_files() {
            let value = read_json(&schema_dir().join(&name));
            let url = format!("{BASE}{name}");
            assert_eq!(
                value["$id"].as_str(),
                Some(url.as_str()),
                "{name}: `$id` must be its own URL"
            );
            compiler.add_resource(&url, value).unwrap();
        }
        let mut spec = Spec {
            schemas: Schemas::new(),
            compiler,
            index: read_json(&schema_dir().join("index.json")),
        };
        // Compile every file up front: a broken schema fails here, not when an example needs it.
        for name in schema_files() {
            spec.compile(&name);
        }
        spec
    }

    /// `file.schema.json` or `file.schema.json#/$defs/x`, relative to the schema folder.
    fn compile(&mut self, rel: &str) -> SchemaIndex {
        let url = format!("{BASE}{rel}");
        self.compiler
            .compile(&url, &mut self.schemas)
            .unwrap_or_else(|e| panic!("compiling {rel}: {e:#}"))
    }

    fn check(&mut self, rel: &str, instance: &Value) -> Result<(), String> {
        let idx = self.compile(rel);
        self.schemas
            .validate(instance, idx)
            .map_err(|e| format!("{e:#}"))
    }

    fn method(&self, name: &str, part: &str) -> Option<Option<String>> {
        let m = self.index["methods"].get(name)?;
        Some(m[part].as_str().map(str::to_owned))
    }

    fn event(&self, name: &str) -> Option<String> {
        self.index["events"][name].as_str().map(str::to_owned)
    }
}

/// One fenced block from the doc.
struct Block {
    line: usize,
    lang: String,
    tags: Vec<String>,
    body: String,
}

fn blocks(doc: &str) -> Vec<Block> {
    let mut out = Vec::new();
    let mut open: Option<Block> = None;
    for (i, line) in doc.lines().enumerate() {
        let trimmed = line.trim_start();
        if let Some(info) = trimmed.strip_prefix("```") {
            match open.take() {
                Some(b) => out.push(b),
                None => {
                    let mut words = info.split_whitespace().map(str::to_owned);
                    open = Some(Block {
                        line: i + 1,
                        lang: words.next().unwrap_or_default(),
                        tags: words.collect(),
                        body: String::new(),
                    });
                }
            }
        } else if let Some(b) = open.as_mut() {
            b.body.push_str(line);
            b.body.push('\n');
        }
    }
    assert!(
        open.is_none(),
        "docs/plugin-api.md: a code block is never closed"
    );
    out
}

fn tag<'a>(b: &'a Block, key: &str) -> Option<&'a str> {
    b.tags
        .iter()
        .find_map(|t| t.strip_prefix(key)?.strip_prefix('='))
}

/// What one block must satisfy: (schema, the part of the block it checks). `None` for
/// `schema=none`.
fn target(spec: &Spec, b: &Block, v: &Value) -> Result<Option<(String, Value)>, String> {
    if let Some(s) = tag(b, "schema") {
        return Ok((s != "none").then(|| (s.to_owned(), v.clone())));
    }
    if let Some(m) = tag(b, "result") {
        let schema = spec
            .method(m, "result")
            .ok_or_else(|| format!("`{m}` isn't in index.json"))?;
        let result = v.get("result").ok_or("a result= block needs a `result`")?;
        return match schema {
            Some(s) => Ok(Some((s, result.clone()))),
            None => Ok(Some((
                "plugins-admin.schema.json#/$defs/empty".into(),
                result.clone(),
            ))),
        };
    }
    if let Some(m) = v.get("method").and_then(Value::as_str) {
        if v.get("id").is_none() {
            return Err("a call needs an `id`".into());
        }
        let schema = spec
            .method(m, "params")
            .ok_or_else(|| format!("method `{m}` isn't in index.json"))?;
        let params = v.get("params").cloned().unwrap_or_else(|| json!({}));
        return Ok(Some((
            schema.unwrap_or_else(|| "plugins-admin.schema.json#/$defs/empty".into()),
            params,
        )));
    }
    if let Some(e) = v.get("event").and_then(Value::as_str) {
        let schema = spec
            .event(e)
            .ok_or_else(|| format!("event `{e}` isn't in index.json"))?;
        let data = v.get("data").ok_or("an event needs `data`")?;
        return Ok(Some((schema, data.clone())));
    }
    if let (Some(_), Some(err)) = (v.get("id"), v.get("error")) {
        let schema = spec.index["frame"]["error"].as_str().unwrap().to_owned();
        return Ok(Some((schema, err.clone())));
    }
    Err("not a frame: tag it `schema=<file>` or `result=<method>`".into())
}

#[test]
fn every_example_in_the_doc_fits_its_schema() {
    let doc = std::fs::read_to_string(repo().join("docs/plugin-api.md")).unwrap();
    let mut spec = Spec::load();
    let mut problems = Vec::new();
    let mut checked = 0;
    for b in blocks(&doc) {
        let value: Value = match b.lang.as_str() {
            "json" => match serde_json::from_str(&b.body) {
                Ok(v) => v,
                Err(e) => {
                    problems.push(format!("line {}: not JSON: {e}", b.line));
                    continue;
                }
            },
            "toml" => match toml::from_str::<toml::Table>(&b.body) {
                Ok(t) => serde_json::to_value(t).unwrap(),
                Err(e) => {
                    problems.push(format!("line {}: not TOML: {e}", b.line));
                    continue;
                }
            },
            _ => continue,
        };
        match target(&spec, &b, &value) {
            Err(e) => problems.push(format!("line {}: {e}", b.line)),
            Ok(None) => {}
            Ok(Some((schema, part))) => {
                checked += 1;
                if let Err(e) = spec.check(&schema, &part) {
                    problems.push(format!("line {}: doesn't fit {schema}:\n{e}", b.line));
                }
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n\n"));
    assert!(checked >= 20, "only {checked} examples were checked");
}

#[test]
fn the_index_and_the_doc_agree() {
    let doc = std::fs::read_to_string(repo().join("docs/plugin-api.md")).unwrap();
    let spec = Spec::load();
    let mut problems = Vec::new();
    let mut referenced = std::collections::BTreeSet::new();
    let mut note = |rel: &str| {
        referenced.insert(rel.split('#').next().unwrap().to_owned());
    };
    let methods = spec.index["methods"].as_object().unwrap();
    for (name, m) in methods {
        for part in ["params", "result"] {
            if let Some(rel) = m[part].as_str() {
                note(rel);
            }
        }
        if !doc.contains(&format!("`{name}`")) {
            problems.push(format!("method `{name}` is in index.json but not the doc"));
        }
    }
    for (name, rel) in spec.index["events"].as_object().unwrap() {
        note(rel.as_str().unwrap());
        if !doc.contains(&format!("`{name}`")) {
            problems.push(format!("event `{name}` is in index.json but not the doc"));
        }
    }
    note(spec.index["frame"]["error"].as_str().unwrap());
    // Referenced only from other schemas.
    for indirect in ["manifest.schema.json", "scope.schema.json"] {
        note(indirect);
    }
    for name in schema_files() {
        if !referenced.contains(&name) {
            problems.push(format!("{name} isn't reachable from index.json"));
        }
        if !doc.contains(&format!("`{name}`")) && !doc.contains(&format!("{name})")) {
            problems.push(format!("{name} isn't named in the doc"));
        }
    }
    for rel in &referenced {
        if !schema_dir().join(rel).exists() {
            problems.push(format!("index.json names {rel}, which doesn't exist"));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn the_schemas_refuse_what_they_should() {
    let mut spec = Spec::load();
    let refused = [
        // A manifest offering a source without asking for sources:provide.
        (
            "manifest.schema.json",
            json!({"id": "x", "name": "x", "version": "1.0.0", "api": "1", "permissions": [],
                   "provides": {"sources": [{"id": "o", "name": "O", "path": "/o"}]}}),
        ),
        // `admin` is never grantable.
        (
            "manifest.schema.json",
            json!({"id": "x", "name": "x", "version": "1.0.0", "api": "1", "permissions": ["admin"]}),
        ),
        // Provider values are taken.
        (
            "manifest.schema.json",
            json!({"id": "engine", "name": "x", "version": "1.0.0", "api": "1", "permissions": []}),
        ),
        // A base_url off the machine.
        (
            "plugin-hello.schema.json",
            json!({"id": "x", "version": "1.0.0", "api": "1", "base_url": "http://10.0.0.5:3131"}),
        ),
        // Offering a dock with nowhere to load it from.
        (
            "plugin-hello.schema.json",
            json!({"id": "x", "version": "1.0.0", "api": "1", "provides": {"docks": ["d"]}}),
        ),
        // An emote over plain http.
        (
            "chat-message.schema.json",
            json!({"id": "1", "at": "2026-12-07T20:00:00Z", "platform": "twitch", "channel": "c",
                   "user": {"id": "1", "display": "a"}, "kind": "chat",
                   "parts": [{"type": "emote", "url": "http://x/e.png", "alt": "e"}]}),
        ),
        // An answer with both a result and an error.
        (
            "plugin-action.schema.json#/$defs/result",
            json!({"call_id": "c", "result": 1, "error": {"code": 500, "message": "no"}}),
        ),
        // Bits on a Super Chat.
        (
            "stream-event.schema.json",
            json!({"at": "2026-12-07T20:00:00Z", "platform": "youtube", "kind": "super_chat",
                   "amount": {"bits": 100}}),
        ),
        // A gifted follow.
        (
            "stream-event.schema.json",
            json!({"at": "2026-12-07T20:00:00Z", "platform": "twitch", "kind": "follow",
                   "gifted": true}),
        ),
        // A drop without a reason.
        ("publish-result.schema.json", json!({"accepted": false})),
    ];
    for (schema, v) in refused {
        assert!(
            spec.check(schema, &v).is_err(),
            "{schema} should refuse {v}"
        );
    }
}

/// Fails to compile when `Kind` gains a variant, so this list (and the schema) gets it too.
fn every_kind() -> Vec<Kind> {
    use Kind::*;
    let all = [
        Follow,
        Sub,
        Resub,
        Gift,
        Cheer,
        SuperChat,
        SuperSticker,
        Member,
        MemberMilestone,
        MemberGift,
        Raid,
        Redemption,
        HypeTrain,
        Charity,
        Donation,
        Purchase,
    ];
    for k in all {
        match k {
            Follow | Sub | Resub | Gift | Cheer | SuperChat | SuperSticker | Member
            | MemberMilestone | MemberGift | Raid | Redemption | HypeTrain | Charity | Donation
            | Purchase => {}
        }
    }
    all.to_vec()
}

fn event(kind: Kind, platform: Platform, amount: Option<Amount>) -> StreamEvent {
    let mut e: StreamEvent = serde_json::from_value(json!({
        "at": "2026-12-07T20:21:09Z", "platform": "twitch", "kind": "follow"
    }))
    .unwrap();
    e.kind = kind;
    e.platform = platform;
    e.amount = amount;
    e
}

#[test]
fn rust_stream_events_fit_the_schema() {
    let mut spec = Spec::load();
    let schema = "stream-event.schema.json";

    // The schema's kinds are exactly Rust's.
    let schema_json = read_json(&schema_dir().join(schema));
    let schema_kinds: Vec<String> = schema_json["properties"]["kind"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| k.as_str().unwrap().to_owned())
        .collect();
    let rust_kinds: Vec<String> = every_kind()
        .into_iter()
        .map(|k| {
            serde_json::to_value(k)
                .unwrap()
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(schema_kinds, rust_kinds);

    let mut events = Vec::new();
    for kind in every_kind() {
        events.push(event(kind, Platform::Twitch, None));
    }
    let money = || Amount::Money {
        micros: 5_000_000,
        currency: "USD".into(),
    };
    events.extend([
        event(
            Kind::Cheer,
            Platform::Twitch,
            Some(Amount::Bits { bits: 100 }),
        ),
        event(Kind::SuperChat, Platform::Youtube, Some(money())),
        event(Kind::Donation, Platform::External, Some(money())),
        event(
            Kind::Gift,
            Platform::Twitch,
            Some(Amount::Subs {
                count: 5,
                tier: Some("1000".into()),
            }),
        ),
        event(
            Kind::Raid,
            Platform::Twitch,
            Some(Amount::Viewers { viewers: 42 }),
        ),
        event(
            Kind::HypeTrain,
            Platform::Twitch,
            Some(Amount::HypeTrain {
                level: 3,
                total: 4200,
                goal: Some(5000),
                ended: true,
            }),
        ),
    ]);
    // Every optional field at once, engine-set ones included.
    let mut full = event(
        Kind::Member,
        Platform::Youtube,
        Some(Amount::Subs {
            count: 1,
            tier: None,
        }),
    );
    full.id = 7;
    full.platform_id = Some("LCC.x".into());
    full.user = User {
        id: Some("UC1".into()),
        login: Some("a".into()),
        display: "A".into(),
        anonymous: false,
    };
    full.usd_cents = Some(499);
    full.message = Some("hi".into());
    full.gifter_total = Some(3);
    full.gifted = true;
    full.gift_platform_id = Some("LCC.gift".into());
    full.gift_of = Some(6);
    full.test = true;
    full.ack = true;
    full.hidden = true;
    full.message_removed = true;
    full.refund = true;
    events.push(full);

    for e in &events {
        assert_eq!(e.validate(), Ok(()), "{e:?}");
        let v = serde_json::to_value(e).unwrap();
        if let Err(err) = spec.check(schema, &v) {
            panic!("{v} doesn't fit {schema}:\n{err}");
        }
    }

    // What the Rust model refuses, the schema refuses.
    let wrong = event(
        Kind::SuperChat,
        Platform::Youtube,
        Some(Amount::Bits { bits: 1 }),
    );
    assert!(wrong.validate().is_err());
    assert!(
        spec.check(schema, &serde_json::to_value(&wrong).unwrap())
            .is_err()
    );

    let removal = Removal {
        platform: Platform::Youtube,
        user: User {
            id: Some("UC1".into()),
            ..User::default()
        },
        message_id: None,
        event_id: Some("LCC.x".into()),
    };
    let v = serde_json::to_value(&removal).unwrap();
    if let Err(err) = spec.check("stream-event.schema.json#/$defs/removal", &v) {
        panic!("{v} doesn't fit the removal schema:\n{err}");
    }
}

#[test]
fn the_doc_s_stream_events_are_ones_the_engine_takes() {
    let doc = std::fs::read_to_string(repo().join("docs/plugin-api.md")).unwrap();
    let mut seen = 0;
    for b in blocks(&doc).into_iter().filter(|b| b.lang == "json") {
        let v: Value = serde_json::from_str(&b.body).unwrap();
        let e = match (v["method"].as_str(), v["event"].as_str()) {
            (Some("stream-events.publish"), _) => v["params"].clone(),
            (_, Some("stream.event")) => v["data"].clone(),
            (Some("stream-events.remove"), _) => {
                serde_json::from_value::<Removal>(v["params"].clone())
                    .unwrap_or_else(|e| panic!("line {}: {e}", b.line));
                continue;
            }
            _ => continue,
        };
        let e: StreamEvent =
            serde_json::from_value(e).unwrap_or_else(|e| panic!("line {}: {e}", b.line));
        assert_eq!(e.validate(), Ok(()), "line {}", b.line);
        seen += 1;
    }
    assert!(seen >= 2);
}

/// The manifest code (#234) and the spec agree: the scopes a manifest may ask for, every
/// manifest in the doc, and what `plugins.list` and `plugin.state` send.
#[test]
fn the_plugin_registry_matches_the_spec() {
    use castwright_core::plugins::{self, Registry};

    let mut spec = Spec::load();
    let scopes = read_json(&schema_dir().join("scope.schema.json"));
    let schema_scopes: Vec<&str> = scopes["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap())
        .collect();
    assert_eq!(plugins::SCOPES, schema_scopes.as_slice());
    for slot in plugins::SLOTS {
        spec.check("plugin-hello-result.schema.json#/$defs/slot", &json!(slot))
            .unwrap_or_else(|e| panic!("slot {slot}: {e}"));
    }

    // Every manifest in the doc parses, with no unknown keys, and they all go in one
    // plugins folder to check the list against its schema.
    let doc = std::fs::read_to_string(repo().join("docs/plugin-api.md")).unwrap();
    let dir = std::env::temp_dir().join(format!("cw-spec-plugins-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut n = 0;
    for b in blocks(&doc) {
        if b.lang != "toml" || tag(&b, "schema") != Some("manifest.schema.json") {
            continue;
        }
        let p = plugins::parse(&b.body)
            .unwrap_or_else(|e| panic!("docs/plugin-api.md:{}: {e}", b.line));
        assert!(p.warnings.is_empty(), "line {}: {:?}", b.line, p.warnings);
        let d = dir.join(&p.manifest.id);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(plugins::MANIFEST), &b.body).unwrap();
        n += 1;
    }
    assert!(n > 0, "the doc has no manifest");
    std::fs::create_dir_all(dir.join("echo")).unwrap();
    std::fs::write(
        dir.join("echo").join(plugins::MANIFEST),
        "id = 'echo'\nname = 'Echo'\nversion = '0.1.0'\napi = '2'\npermissions = []\n",
    )
    .unwrap();

    let config: toml::Table = r#"
        [plugins.duplexchat]
        enabled = true
        granted = ["chat:publish", "state:read"]
        "#
    .parse()
    .unwrap();
    let (mut r, problems) = Registry::from_config(Some(dir.clone()), &config);
    assert!(problems.is_empty(), "{problems:?}");
    let list = r.list_json();
    spec.check("plugins-admin.schema.json#/$defs/list-result", &list)
        .unwrap_or_else(|e| panic!("{e}\n{list:#}"));
    let states: Vec<&str> = list["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["state"].as_str().unwrap())
        .collect();
    assert!(
        states.contains(&"invalid") && states.contains(&"needs-approval"),
        "{states:?}"
    );

    let change = r
        .set_state(
            "duplexchat",
            plugins::State::Backoff,
            Some("exited with status 2".into()),
        )
        .unwrap();
    spec.check("plugin-state.schema.json", &change.to_json())
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// The chat stream (#237) and the spec agree: Rust's `ChatEvent`s fit `chat-event.schema.json`
/// and their data its event schemas, and every chat frame in the doc is one the engine takes.
#[test]
fn chat_events_match_the_spec() {
    use castwright_core::chat::{ChatEvent, ChatMessage, Kind, Part, Platform, User, UserRef};

    let mut spec = Spec::load();
    let message = ChatMessage {
        id: "b6f1c0de".into(),
        at: "2026-12-07T20:15:42.120Z".into(),
        platform: Platform::Twitch,
        channel: "iammrcupp".into(),
        user: User {
            id: "41245072".into(),
            display: "Solder_Fumes".into(),
            login: Some("solder_fumes".into()),
            color: Some("#1E90FF".into()),
            roles: vec!["subscriber".into(), "vip".into()],
        },
        parts: vec![
            Part::Text {
                text: "that cap is cooked ".into(),
            },
            Part::Emote {
                url: "https://static-cdn.jtvnw.net/emoticons/v2/25/default/dark/1.0".into(),
                alt: "Kappa".into(),
            },
        ],
        kind: Kind::Highlight,
        provider: "duplexchat".into(),
    };
    let events = [
        ChatEvent::Message(message.clone()),
        ChatEvent::Delete {
            platform: Platform::Youtube,
            id: "LCC.x".into(),
        },
        ChatEvent::DeleteUser {
            platform: Platform::Youtube,
            user: UserRef {
                id: "UCq3".into(),
                login: None,
            },
        },
        ChatEvent::Clear { platform: None },
        ChatEvent::Clear {
            platform: Some(Platform::Twitch),
        },
    ];
    for e in &events {
        let v = serde_json::to_value(e).unwrap();
        if let Err(err) = spec.check("chat-event.schema.json", &v) {
            panic!("{v} doesn't fit chat-event.schema.json:\n{err}");
        }
        let index = read_json(&schema_dir().join("index.json"));
        let data_schema = index["events"][e.name()].as_str().unwrap().to_owned();
        if let Err(err) = spec.check(&data_schema, &e.data()) {
            panic!("{} doesn't fit {data_schema}:\n{err}", e.data());
        }
    }
    let got = json!({ "messages": [message] });
    spec.check("chat-get.schema.json#/$defs/result", &got)
        .unwrap_or_else(|e| panic!("chat.get's result: {e}"));

    let doc = std::fs::read_to_string(repo().join("docs/plugin-api.md")).unwrap();
    let mut seen = 0;
    for b in blocks(&doc).into_iter().filter(|b| b.lang == "json") {
        let v: Value = serde_json::from_str(&b.body).unwrap();
        let frame = match (v["method"].as_str(), v["event"].as_str()) {
            (Some("chat.publish"), _) => v["params"].clone(),
            // The engine's YouTube chat feed (#529) isn't the chat stream.
            (_, Some(e)) if e.starts_with("chat.youtube.") => continue,
            (_, Some(e)) if e.starts_with("chat.") => v.clone(),
            _ => continue,
        };
        let e: ChatEvent =
            serde_json::from_value(frame).unwrap_or_else(|e| panic!("line {}: {e}", b.line));
        if let ChatEvent::Message(m) = &e {
            assert_eq!(m.check(), Ok(()), "line {}", b.line);
        }
        seen += 1;
    }
    assert!(seen >= 4, "{seen}");
}

/// Providers (#238): what `providers.get` and `providers.set` answer fits the schema, and the
/// doc's `providers.set` example is one the engine takes.
#[test]
fn providers_match_the_spec() {
    use castwright_core::plugins::Providers;

    let mut spec = Spec::load();
    let mut p = Providers::default();
    let v = serde_json::to_value(p.slots()).unwrap();
    spec.check("plugins-admin.schema.json#/$defs/providers", &v)
        .unwrap_or_else(|e| panic!("{v}: {e}"));
    let doc = std::fs::read_to_string(repo().join("docs/plugin-api.md")).unwrap();
    let mut seen = 0;
    for b in blocks(&doc).into_iter().filter(|b| b.lang == "json") {
        let v: Value = serde_json::from_str(&b.body).unwrap();
        if v["method"] != "providers.set" {
            continue;
        }
        for (slot, value) in v["params"].as_object().unwrap() {
            p.set(slot, value.as_str().unwrap())
                .unwrap_or_else(|e| panic!("line {}: {e}", b.line));
        }
        seen += 1;
    }
    assert_eq!(seen, 1);
    let v = serde_json::to_value(p.slots()).unwrap();
    spec.check("plugins-admin.schema.json#/$defs/providers", &v)
        .unwrap_or_else(|e| panic!("{v}: {e}"));
}
