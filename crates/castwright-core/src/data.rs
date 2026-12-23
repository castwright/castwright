// SPDX-License-Identifier: AGPL-3.0-or-later
//! The data channel (§2.12): named live values. Producers set them (benchhud's feeds, API
//! clients), anyone may read or watch them, and the latest value per key is all that's kept.
//!
//! **What may go on air is a whitelist.** A data-bound source only ever sees a key the
//! whitelist names, so a value added later stays off stream until someone decides otherwise.
//! On top of it, a key that names a customer, a serial or symptoms is never on air, whatever
//! the whitelist says: those identify the owner of a device on the bench (brief §2b, §7).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// The longest key.
pub const MAX_KEY: usize = 64;
/// The largest value, as JSON.
pub const MAX_VALUE: usize = 16 * 1024;

/// Words that keep a key off air even if the whitelist names it.
const NEVER_ON_AIR: &[&str] = &["customer", "serial", "symptoms"];

/// What goes on air when the config doesn't say: the bench's meters and thermals, now playing
/// (benchhud's and the CDJs', `dj.*`, #685),
/// the job card's whitelisted fields (the same ones benchhud's own job card shows, plus the
/// bench's own one-line `job.fault`, #686), this stream's totals and the sub counts. Viewer and follower counts aren't: they're for the desk unless
/// `[data] on_air` names them.
pub const DEFAULT_ON_AIR: &[&str] = &[
    "psu.*",
    "dmm.*",
    "thermal.*",
    "nowplaying.*",
    "dj.*",
    "job.id",
    "job.device",
    "job.board_id",
    "job.status",
    "job.external_ref",
    "job.fault",
    "session.*",
    "subs.*",
];

/// The data channel's settings (`[data]` in the config).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DataConfig {
    /// benchhud's browser-source server, e.g. `http://127.0.0.1:8780`: its meter, job card and
    /// now-playing feeds become `psu.*`, `dmm.*`, `job.*` and `nowplaying.*`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub benchhud: Option<String>,
    /// Keys a data-bound source may show: exact keys, or a prefix ending in `.*`. Replaces
    /// [`DEFAULT_ON_AIR`] when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_air: Option<Vec<String>>,
}

impl DataConfig {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum DataError {
    #[error("a key is 1–{MAX_KEY} lowercase letters, digits, `_` and `-`, in dot-separated parts")]
    BadKey,
    #[error("a value may be at most {MAX_VALUE} bytes as JSON")]
    TooBig,
    /// The gate ([`DataStore::set_gate`]) refused this writer for this key: it isn't the
    /// key's provider (#238).
    #[error("only the selected provider writes this key")]
    NotProvider,
}

/// Whether `key` is a usable key: dot-separated parts of `[a-z0-9_-]`.
pub fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_KEY
        && key.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        })
}

/// Whether `key` matches `pattern`: the same key, `*` for any key, or `prefix.*` for any key
/// under `prefix`.
pub fn matches(pattern: &str, key: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some("") => true,
        Some(prefix) if prefix.ends_with('.') => key.starts_with(prefix),
        _ => pattern == key,
    }
}

/// Which keys may reach an on-air source.
#[derive(Debug, Clone, PartialEq)]
pub struct Whitelist(Vec<String>);

impl Default for Whitelist {
    fn default() -> Self {
        Self(DEFAULT_ON_AIR.iter().map(|s| s.to_string()).collect())
    }
}

impl Whitelist {
    pub fn new(patterns: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self(patterns.into_iter().map(Into::into).collect())
    }

    pub fn from_config(c: &DataConfig) -> Self {
        c.on_air.as_ref().map(Self::new).unwrap_or_default()
    }

    pub fn allows(&self, key: &str) -> bool {
        let never = key
            .split('.')
            .any(|part| NEVER_ON_AIR.iter().any(|w| part.contains(w)));
        !never && self.0.iter().any(|p| matches(p, key))
    }
}

/// One key's latest value.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Entry {
    pub value: serde_json::Value,
    /// When it was set, in ms since the Unix epoch.
    pub at_ms: u64,
    /// Who set it: `benchhud`, `api`, …
    pub by: String,
    /// Whether an on-air source may show it.
    pub on_air: bool,
}

type Listener = Arc<dyn Fn(&str, &Entry) + Send + Sync>;

/// Decides whether writer `by` may set `key` (#238's provider slots).
pub type Gate = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

/// The channel's values, and who to tell when one changes.
pub struct DataStore {
    values: Mutex<BTreeMap<String, Entry>>,
    whitelist: Whitelist,
    listeners: Mutex<Vec<(u64, Listener)>>,
    next_listener: std::sync::atomic::AtomicU64,
    gate: Mutex<Option<Gate>>,
}

impl Default for DataStore {
    fn default() -> Self {
        Self::new(Whitelist::default())
    }
}

impl DataStore {
    pub fn new(whitelist: Whitelist) -> Self {
        Self {
            values: Default::default(),
            whitelist,
            listeners: Default::default(),
            next_listener: Default::default(),
            gate: Default::default(),
        }
    }

    /// Every write first asks `gate(key, by)`; a `false` is [`DataError::NotProvider`]. The
    /// API uses it so the count keys (`viewers.<platform>`, `subs.<platform>`) take writes
    /// only from their slot's provider, the engine's own counters included.
    pub fn set_gate(&self, gate: Gate) {
        *self.gate.lock().unwrap() = Some(gate);
    }

    /// Call `f` with each change (after it's stored), from whichever thread made it, until
    /// [`unsubscribe`](Self::unsubscribe) is called with the id returned.
    pub fn subscribe(&self, f: impl Fn(&str, &Entry) + Send + Sync + 'static) -> u64 {
        let id = self
            .next_listener
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.listeners.lock().unwrap().push((id, Arc::new(f)));
        id
    }

    pub fn unsubscribe(&self, id: u64) {
        self.listeners.lock().unwrap().retain(|(i, _)| *i != id);
    }

    /// Set `key` to `value`. Setting a key to the value it already has changes nothing and
    /// tells no one.
    pub fn set(&self, key: &str, value: serde_json::Value, by: &str) -> Result<(), DataError> {
        if !valid_key(key) {
            return Err(DataError::BadKey);
        }
        if serde_json::to_vec(&value).map_or(true, |v| v.len() > MAX_VALUE) {
            return Err(DataError::TooBig);
        }
        let gate = self.gate.lock().unwrap().clone();
        if gate.is_some_and(|g| !g(key, by)) {
            return Err(DataError::NotProvider);
        }
        let entry = Entry {
            value,
            at_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64),
            by: by.into(),
            on_air: self.whitelist.allows(key),
        };
        {
            let mut values = self.values.lock().unwrap();
            if values.get(key).is_some_and(|e| e.value == entry.value) {
                return Ok(());
            }
            values.insert(key.into(), entry.clone());
        }
        let listeners: Vec<Listener> = self
            .listeners
            .lock()
            .unwrap()
            .iter()
            .map(|(_, f)| f.clone())
            .collect();
        for f in listeners {
            f(key, &entry);
        }
        Ok(())
    }

    pub fn get(&self, key: &str) -> Option<Entry> {
        self.values.lock().unwrap().get(key).cloned()
    }

    /// Every key matching any of `patterns`, with its entry.
    pub fn matching(&self, patterns: &[String]) -> BTreeMap<String, Entry> {
        self.values
            .lock()
            .unwrap()
            .iter()
            .filter(|(k, _)| patterns.iter().any(|p| matches(p, k)))
            .map(|(k, e)| (k.clone(), e.clone()))
            .collect()
    }

    pub fn all(&self) -> BTreeMap<String, Entry> {
        self.values.lock().unwrap().clone()
    }

    /// Copies every key under prefix `from` (`plugin.duplexchat.`) to the same key under
    /// `to` (`plugin.chatwright.`), each with its writer, unless the new key has a value
    /// already. Nothing is removed. Returns how many were copied.
    pub fn copy_missing(&self, from: &str, to: &str) -> usize {
        let old: Vec<(String, Entry)> = self
            .all()
            .into_iter()
            .filter_map(|(k, e)| Some((format!("{to}{}", k.strip_prefix(from)?), e)))
            .collect();
        old.into_iter()
            .filter(|(k, e)| self.get(k).is_none() && self.set(k, e.value.clone(), &e.by).is_ok())
            .count()
    }

    /// `key`'s value for an on-air source: `None` unless the whitelist allows it.
    pub fn on_air(&self, key: &str) -> Option<serde_json::Value> {
        if !self.whitelist.allows(key) {
            return None;
        }
        self.get(key).map(|e| e.value)
    }

    pub fn whitelist(&self) -> &Whitelist {
        &self.whitelist
    }
}

/// The keys in `template`'s `{{key}}` placeholders, in order.
pub fn placeholders(template: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else { break };
        keys.push(after[..end].trim().to_string());
        rest = &after[end + 2..];
    }
    keys
}

/// `template` with each `{{key}}` replaced by what `value` gives for it (blank for `None`).
pub fn fill(template: &str, value: impl Fn(&str) -> Option<serde_json::Value>) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else { break };
        out.push_str(&rest[..start]);
        if let Some(v) = value(after[..end].trim()) {
            out.push_str(&show(&v));
        }
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}

/// A value as text: strings bare, nothing for null, anything else as JSON.
fn show(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Null => String::new(),
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn keys_are_dotted_lowercase_parts() {
        for good in ["psu.watts", "job.board_id", "a", "x-1.y_2"] {
            assert!(valid_key(good), "{good}");
        }
        for bad in [
            "",
            "PSU.watts",
            "psu..watts",
            ".psu",
            "psu.",
            "psu watts",
            &"a".repeat(65),
        ] {
            assert!(!valid_key(bad), "{bad}");
        }
    }

    #[test]
    fn patterns_match_exact_keys_and_whole_prefixes() {
        assert!(matches("psu.*", "psu.watts"));
        assert!(!matches("psu.*", "psux.watts"));
        assert!(!matches("psu.*", "psu"));
        assert!(matches("*", "anything.at.all"));
        assert!(matches("job.device", "job.device"));
        assert!(!matches("job.device", "job.device_owner"));
    }

    #[test]
    fn the_default_whitelist_lets_the_meters_on_and_keeps_customers_off() {
        let w = Whitelist::default();
        for on in [
            "psu.watts",
            "dmm.value",
            "nowplaying.title",
            "job.device",
            "job.status",
            "job.fault",
            "thermal.board",
        ] {
            assert!(w.allows(on), "{on}");
        }
        for off in [
            "job.customer",
            "job.serial",
            "job.symptoms",
            "job.notes",
            "bench.secret",
        ] {
            assert!(!w.allows(off), "{off}");
        }
    }

    #[test]
    fn stream_totals_and_subs_are_on_air_by_default_but_viewers_and_followers_are_not() {
        use crate::stream_events::keys;
        let w = Whitelist::default();
        for on in [
            keys::SESSION_BITS,
            keys::SESSION_GIFTS,
            keys::SESSION_MEMBERS,
            keys::SESSION_SUPER_CHATS,
            keys::SUBS_TWITCH,
            keys::SUBS_YOUTUBE,
        ] {
            assert!(w.allows(on), "{on}");
        }
        for off in [
            keys::VIEWERS_TWITCH,
            keys::VIEWERS_YOUTUBE,
            keys::VIEWERS_TOTAL,
            keys::FOLLOWERS_TWITCH,
        ] {
            assert!(!w.allows(off), "{off}");
        }
        // Naming them in `[data] on_air` puts them on air.
        assert!(Whitelist::new(["viewers.*"]).allows(keys::VIEWERS_TOTAL));
    }

    #[test]
    fn customer_serial_and_symptoms_never_go_on_air_even_when_whitelisted() {
        let w = Whitelist::new(["*", "job.customer", "psu.*"]);
        assert!(w.allows("psu.watts"));
        for off in [
            "job.customer",
            "job.customer_name",
            "psu.serial",
            "job.symptoms",
            "serial_no",
        ] {
            assert!(!w.allows(off), "{off}");
        }
    }

    #[test]
    fn a_store_keeps_the_latest_value_and_says_when_it_changes() {
        let store = DataStore::default();
        let seen = Arc::new(Mutex::new(Vec::new()));
        {
            let seen = seen.clone();
            store
                .subscribe(move |k, e| seen.lock().unwrap().push((k.to_string(), e.value.clone())));
        }
        store.set("psu.watts", json!("12.0 W"), "benchhud").unwrap();
        store.set("psu.watts", json!("12.0 W"), "benchhud").unwrap();
        store.set("psu.watts", json!("12.5 W"), "benchhud").unwrap();
        store.set("job.customer", json!("Jo"), "api").unwrap();
        assert_eq!(store.get("psu.watts").unwrap().value, json!("12.5 W"));
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                ("psu.watts".into(), json!("12.0 W")),
                ("psu.watts".into(), json!("12.5 W")),
                ("job.customer".into(), json!("Jo")),
            ]
        );
        assert_eq!(store.on_air("psu.watts"), Some(json!("12.5 W")));
        assert_eq!(store.on_air("job.customer"), None);
        assert!(!store.get("job.customer").unwrap().on_air);
        assert_eq!(
            store.matching(&["psu.*".into()]).keys().collect::<Vec<_>>(),
            ["psu.watts"]
        );
    }

    #[test]
    fn bad_keys_and_huge_values_are_refused() {
        let store = DataStore::default();
        assert_eq!(
            store.set("Bad Key", json!(1), "api"),
            Err(DataError::BadKey)
        );
        assert_eq!(
            store.set("big", json!("x".repeat(MAX_VALUE)), "api"),
            Err(DataError::TooBig)
        );
        assert!(store.all().is_empty());
    }

    #[test]
    fn a_gate_refuses_writers_it_doesn_t_take() {
        let store = DataStore::default();
        store.set("viewers.youtube", json!(3), "youtube").unwrap();
        store.set_gate(Arc::new(|key, by| {
            key != "viewers.youtube" || by == "plugin:dx"
        }));
        assert_eq!(
            store.set("viewers.youtube", json!(4), "youtube"),
            Err(DataError::NotProvider)
        );
        store.set("viewers.youtube", json!(5), "plugin:dx").unwrap();
        store.set("psu.watts", json!(1), "benchhud").unwrap();
        assert_eq!(store.get("viewers.youtube").unwrap().value, json!(5));
    }
}
