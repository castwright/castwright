// SPDX-License-Identifier: AGPL-3.0-or-later
//! Providers (#238, `docs/plugin-api.md` §10): one producer per platform per kind. The
//! engine (EventSub, YouTube's API) and a plugin (duplexchat) can both see the same sub, and
//! IRC and EventSub don't share ids, so de-duplicating can't fix a doubled leaderboard. Each
//! slot names who it takes from instead: `chat.<platform>`, `events.<platform>`,
//! `viewers.<platform>`, `subs.<platform>`, each `"engine"`, a plugin id, or `"off"`.
//!
//! - **Chat** ([`crate::chat`]) and **stream events** (`stream-events.publish`,
//!   `stream-events.remove`, `POST /stream-events` with a plugin token) from anyone but the
//!   slot's provider answer `{accepted: false, reason: "not-provider"}` and are counted in
//!   `plugin.<id>.dropped`. The engine's own Twitch and YouTube events are dropped too
//!   when the slot isn't `engine`.
//! - **Count keys**: `viewers.<platform>` and `subs.<platform>` take writes only from their
//!   slot's provider: a gate on the data store refuses everyone else, the engine's own
//!   pollers included. A plugin holding the slot writes them with `data.set` under
//!   `data:write:own`; another plugin gets a 403 and a count.
//! - **No automatic fallback.** When the provider is down its slots go quiet.
//! - `providers.get` / `GET /providers`: every slot. `providers.set` / `POST /providers`
//!   {slot: value, …}: just the slots it changes, answered with all of them. Both `admin`.
//!   `engine` for a chat slot, a bad value or a plugin id the engine doesn't know is a 400,
//!   and nothing changes. Then `admin` connections hear `providers` (every slot), and each
//!   plugin whose slots changed hears `plugin.providers` {providing} on its own connection.
//!
//! `[providers]` in the engine config is where slots start. `providers.set` keeps its
//! changes in a file of their own ([`crate::Api::with_providers_file`]), read over the config
//! at the next start, so the scene editor's saves of the config never fight it.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use castwright_core::plugins::{Producer, Providers, SLOTS};

use crate::{ApiError, AppState, Reply};

/// Where the slots live: the plugin registry's, or the API's own without one.
#[derive(Clone, Default)]
pub(crate) struct Slots {
    pub(crate) plugins: Option<crate::SharedPlugins>,
    pub(crate) fallback: Arc<Mutex<Providers>>,
}

impl Slots {
    pub(crate) fn with<R>(&self, f: impl FnOnce(&Providers) -> R) -> R {
        match &self.plugins {
            Some(r) => f(r.lock().unwrap().providers()),
            None => f(&self.fallback.lock().unwrap()),
        }
    }

    fn replace(&self, p: Providers) {
        match &self.plugins {
            Some(r) => r.lock().unwrap().set_providers(p),
            None => *self.fallback.lock().unwrap() = p,
        }
    }

    /// The data store's gate: count keys take writes only from their slot's provider. The
    /// API token (`api`) writes anything; `plugin:<id>` is a plugin; any other writer is
    /// one of the engine's own.
    pub(crate) fn gate(&self, key: &str, by: &str) -> bool {
        let Some(slot) = Providers::count_slot(key) else {
            return true;
        };
        if by == "api" {
            return true;
        }
        let from = by
            .strip_prefix("plugin:")
            .map_or(Producer::Engine, Producer::Plugin);
        self.with(|p| p.accepts(slot, from))
    }
}

impl AppState {
    /// Runs `f` on the provider slots.
    pub(crate) fn with_providers<R>(&self, f: impl FnOnce(&Providers) -> R) -> R {
        self.slots.with(f)
    }

    /// Whether plugin `id` is the selected provider for `slot`.
    pub(crate) fn provides(&self, id: &str, slot: &str) -> bool {
        self.with_providers(|p| p.accepts(slot, Producer::Plugin(id)))
    }

    /// Whether the engine's own clients provide `slot`.
    pub(crate) fn engine_provides(&self, slot: &str) -> bool {
        self.with_providers(|p| p.accepts(slot, Producer::Engine))
    }

    pub(crate) fn providers_get(&self) -> Reply {
        Ok(self.with_providers(|p| serde_json::to_value(p.slots()).unwrap_or_default()))
    }

    pub(crate) fn providers_set(&self, changes: BTreeMap<String, String>) -> Reply {
        let bad = |m: String| ApiError::new(StatusCode::BAD_REQUEST, m);
        let known = |id: &str| match &self.plugins {
            Some(r) => r.lock().unwrap().get(id).is_some(),
            None => false,
        };
        let old = self.with_providers(Providers::clone);
        let mut new = old.clone();
        for (slot, value) in &changes {
            // A renamed plugin's old id is kept as its new one (`duplexchat` → chatwright).
            new.set_saved(slot, value).map_err(bad)?;
            if value != castwright_core::plugins::ENGINE
                && value != castwright_core::plugins::OFF
                && !known(value)
            {
                return Err(bad(format!(
                    "{slot}: the engine doesn't know a plugin `{value}`"
                )));
            }
        }
        if new == old {
            return self.providers_get();
        }
        if let Some(path) = &self.providers_file {
            save(path, &new)?;
        }
        self.slots.replace(new.clone());
        let slots = serde_json::to_value(new.slots()).unwrap_or_default();
        self.emit("providers", slots.clone());
        // Each plugin that gained or lost a slot hears its own list.
        use castwright_core::plugins::canonical_plugin_id;
        let mut ids: Vec<&str> = old
            .slots()
            .values()
            .map(|v| canonical_plugin_id(v))
            .collect();
        ids.extend(new.slots().values().map(|v| canonical_plugin_id(v)));
        ids.sort_unstable();
        ids.dedup();
        for id in ids {
            if id == castwright_core::plugins::ENGINE || id == castwright_core::plugins::OFF {
                continue;
            }
            let (before, after) = (old.providing(id), new.providing(id));
            if before != after {
                self.emit(
                    "plugin.providers",
                    serde_json::json!({ "id": id, "providing": after }),
                );
            }
        }
        Ok(slots)
    }

    /// Reads slots a past `providers.set` kept in `path` over the current ones. A bad entry
    /// is skipped; the problems are returned for the log.
    pub(crate) fn load_providers(&self, path: &Path) -> Vec<String> {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Vec::new();
        };
        let saved: BTreeMap<String, String> = match serde_json::from_str(&text) {
            Ok(m) => m,
            Err(e) => return vec![format!("{}: {e}", path.display())],
        };
        let mut problems = Vec::new();
        let mut p = self.with_providers(Providers::clone);
        for (slot, value) in saved {
            // A renamed plugin's old id comes back as its new one, and is saved that way.
            if let Err(why) = p.set_saved(&slot, &value) {
                problems.push(format!("{}: {why}", path.display()));
            }
        }
        self.slots.replace(p);
        problems
    }
}

/// Every slot, written whole, so the file reads the same whatever the config says later.
fn save(path: &Path, p: &Providers) -> Result<(), ApiError> {
    let fail = |e: std::io::Error| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("couldn't save the providers to {}: {e}", path.display()),
        )
    };
    let slots: BTreeMap<&str, &str> = SLOTS
        .iter()
        .filter_map(|s| p.get(s).map(|v| (*s, v)))
        .collect();
    let text = serde_json::to_string_pretty(&slots).map_err(|e| fail(std::io::Error::other(e)))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(fail)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(fail)?;
    std::fs::rename(&tmp, path).map_err(fail)
}

pub(crate) fn routes() -> axum::Router<AppState> {
    use axum::Json;
    use axum::extract::State;
    use axum::routing::get;
    axum::Router::new().route(
        "/providers",
        get(|State(s): State<AppState>| async move { s.providers_get().map(Json) }).post(
            |State(s): State<AppState>, Json(changes): Json<BTreeMap<String, String>>| async move {
                s.providers_set(changes).map(Json)
            },
        ),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use castwright_core::data::DataStore;
    use castwright_core::plugins::{MANIFEST, Registry};
    use castwright_core::stream_events::{Store, StreamEvent};
    use serde_json::{Value, json};

    use crate::auth::Role;
    use crate::scopes::Scopes;
    use crate::{Api, Controls};

    struct Dir(std::path::PathBuf);
    impl Dir {
        fn new(name: &str) -> Self {
            let d =
                std::env::temp_dir().join(format!("cw-providers-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Self(d)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn plugin(id: &str, scopes: &[&str]) -> Role {
        Role::token(
            crate::tokens::Found {
                id: id.into(),
                hash: "h".into(),
                scopes: Scopes::of(scopes.iter().copied()),
            },
            false,
        )
    }

    /// An engine with duplexchat installed, a stream-events store, live.
    fn engine(dir: &Dir) -> (Api, Arc<DataStore>) {
        let plugins = dir.0.join("plugins");
        std::fs::create_dir_all(plugins.join("duplexchat")).unwrap();
        std::fs::write(
            plugins.join("duplexchat").join(MANIFEST),
            "id = 'duplexchat'\nname = 'duplexchat'\nversion = '1.0.0'\napi = '1'\npermissions = []\n",
        )
        .unwrap();
        let (registry, _) = Registry::from_config(Some(plugins), &toml::Table::new());
        let data = Arc::new(DataStore::default());
        let api = Api::new(
            Arc::new(|| json!({})),
            Controls {
                plugins: Some(Arc::new(Mutex::new(registry))),
                data: Some(data.clone()),
                stream_events: Some(Arc::new(Mutex::new(
                    Store::open(dir.0.join("events")).unwrap(),
                ))),
                ..Default::default()
            },
        );
        api.state.stream_live_changed(true, false);
        (api, data)
    }

    fn sub(platform: &str, platform_id: &str, user: &str) -> Value {
        json!({
            "platform_id": platform_id, "at": "2026-12-07T20:21:09Z", "platform": platform,
            "kind": "sub", "user": { "id": user, "display": user },
            "amount": { "count": 1 }
        })
    }

    fn event(v: Value) -> StreamEvent {
        serde_json::from_value(v).unwrap()
    }

    async fn call(api: &Api, method: &str, params: Value, role: &Role) -> Value {
        let text = json!({ "id": 1, "method": method, "params": params }).to_string();
        api.state.handle(&text, true, role).await
    }

    /// #238's "done when": duplexchat provides YouTube's events and the engine Twitch's.
    /// Both see the same Twitch sub and the same YouTube member; each shows once.
    #[tokio::test]
    async fn each_event_shows_once_on_the_hit_list() {
        let dir = Dir::new("once");
        let (api, data) = engine(&dir);
        let r = call(
            &api,
            "providers.set",
            json!({ "events.youtube": "duplexchat" }),
            &Role::admin(),
        )
        .await;
        assert_eq!(r["result"]["events.youtube"], "chatwright");
        assert_eq!(r["result"]["events.twitch"], "engine");

        let dx = plugin(
            "duplexchat",
            &["events:publish:twitch", "events:publish:youtube"],
        );
        // The same Twitch sub, from EventSub and from duplexchat's IRC USERNOTICE (other ids).
        let engine_twitch = api
            .record_stream_event(event(sub("twitch", "eventsub-1", "alice")))
            .unwrap();
        assert!(engine_twitch.get("event").is_some(), "{engine_twitch}");
        let r = call(
            &api,
            "stream-events.publish",
            sub("twitch", "irc-9", "alice"),
            &dx,
        )
        .await;
        assert_eq!(
            r["result"],
            json!({ "accepted": false, "reason": "not-provider" })
        );
        // The same YouTube member, from the official API and from duplexchat's InnerTube.
        let engine_yt = api
            .record_stream_event(event(sub("youtube", "api-1", "bob")))
            .unwrap();
        assert_eq!(engine_yt, json!({ "dropped": "not-provider" }));
        let r = call(
            &api,
            "stream-events.publish",
            sub("youtube", "LCC.1", "bob"),
            &dx,
        )
        .await;
        assert_eq!(r["result"]["accepted"], true, "{r}");
        assert!(r["result"]["id"].as_u64().is_some());
        // A redelivery is a duplicate, and counted.
        let r = call(
            &api,
            "stream-events.publish",
            sub("youtube", "LCC.1", "bob"),
            &dx,
        )
        .await;
        assert_eq!(r["result"]["reason"], "duplicate");

        let list = call(&api, "stream-events.get", json!({}), &Role::admin()).await;
        let seen: Vec<(String, String)> = list["result"]["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                (
                    e["platform"].as_str().unwrap().to_owned(),
                    e["user"]["display"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        assert_eq!(
            seen,
            [
                ("twitch".to_owned(), "alice".to_owned()),
                ("youtube".to_owned(), "bob".to_owned())
            ]
        );
        assert_eq!(
            data.get("plugin.duplexchat.dropped").unwrap().value,
            json!(2)
        );
    }

    #[tokio::test]
    async fn publishing_needs_the_platform_s_scope_and_external_needs_no_slot() {
        let dir = Dir::new("scope");
        let (api, _) = engine(&dir);
        let dx = plugin("duplexchat", &["events:publish:external"]);
        let r = call(&api, "stream-events.publish", sub("youtube", "y", "u"), &dx).await;
        assert_eq!(r["error"]["code"], 403, "{r}");
        let mut tip = sub("external", "tip-1", "carol");
        tip["kind"] = "donation".into();
        tip["amount"] = json!({ "micros": 5_000_000, "currency": "USD" });
        let r = call(&api, "stream-events.publish", tip.clone(), &dx).await;
        assert_eq!(r["result"]["accepted"], true, "{r}");
        // POST /stream-events with a plugin token follows the same rules.
        tip["platform_id"] = "tip-2".into();
        let r = api.state.stream_post(tip, &dx).unwrap();
        assert_eq!(r["accepted"], true);
        // No events:publish at all is a 403 before anything else.
        let r = call(
            &api,
            "stream-events.publish",
            sub("twitch", "t", "u"),
            &plugin("x", &["chat:publish"]),
        )
        .await;
        assert_eq!(r["error"]["code"], 403);
        // The API token keeps today's behaviour: always external.
        let r = call(
            &api,
            "stream-events.publish",
            sub("twitch", "admin-1", "dave"),
            &Role::admin(),
        )
        .await;
        assert_eq!(r["result"]["accepted"], true, "{r}");
        let list = call(&api, "stream-events.get", json!({}), &Role::admin()).await;
        assert_eq!(list["result"]["events"][2]["platform"], "external");
    }

    #[tokio::test]
    async fn removals_follow_the_events_slot() {
        let dir = Dir::new("remove");
        let (api, _) = engine(&dir);
        call(
            &api,
            "providers.set",
            json!({ "events.youtube": "duplexchat" }),
            &Role::admin(),
        )
        .await;
        let dx = plugin(
            "duplexchat",
            &["events:publish:youtube", "events:publish:twitch"],
        );
        call(
            &api,
            "stream-events.publish",
            sub("youtube", "LCC.1", "bob"),
            &dx,
        )
        .await;
        api.record_stream_event(event(sub("twitch", "es-1", "alice")))
            .unwrap();
        let ban = |p: &str, u: &str| json!({ "platform": p, "user": { "id": u } });

        // The engine's own YouTube removal is dropped: duplexchat owns those events.
        let r = api
            .remove_stream_events(&serde_json::from_value(ban("youtube", "bob")).unwrap())
            .unwrap();
        assert_eq!(r["hidden"], json!([]));
        // duplexchat can't remove Twitch's.
        let r = call(&api, "stream-events.remove", ban("twitch", "alice"), &dx).await;
        assert_eq!(r["result"]["reason"], "not-provider");
        let r = call(&api, "stream-events.remove", ban("youtube", "bob"), &dx).await;
        assert_eq!(r["result"]["accepted"], true);
        let list = call(&api, "stream-events.get", json!({}), &Role::admin()).await;
        let events = list["result"]["events"].as_array().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["platform"], "twitch");
    }

    #[tokio::test]
    async fn count_keys_follow_the_slot() {
        let dir = Dir::new("counts");
        let (api, data) = engine(&dir);
        let dx = plugin("duplexchat", &["data:write:own"]);
        // The engine's poller provides viewers.youtube by default; duplexchat can't write it.
        data.set("viewers.youtube", json!(10), "youtube").unwrap();
        let r = call(
            &api,
            "data.set",
            json!({ "key": "viewers.youtube", "value": 99 }),
            &dx,
        )
        .await;
        assert_eq!(r["error"]["code"], 403, "{r}");
        assert_eq!(
            data.get("plugin.duplexchat.dropped").unwrap().value,
            json!(1)
        );

        call(
            &api,
            "providers.set",
            json!({ "viewers.youtube": "duplexchat" }),
            &Role::admin(),
        )
        .await;
        let r = call(
            &api,
            "data.set",
            json!({ "key": "viewers.youtube", "value": 12 }),
            &dx,
        )
        .await;
        assert_eq!(r["result"]["value"], 12, "{r}");
        // And now the engine's poller is the one refused, quietly.
        assert!(data.set("viewers.youtube", json!(10), "youtube").is_err());
        assert_eq!(data.get("viewers.youtube").unwrap().value, json!(12));
        // Other keys are untouched by the gate; the API token writes anything.
        data.set("viewers.twitch", json!(5), "twitch").unwrap();
        data.set("viewers.youtube", json!(1), "api").unwrap();
        // `off`: only the API token.
        call(
            &api,
            "providers.set",
            json!({ "subs.twitch": "off" }),
            &Role::admin(),
        )
        .await;
        assert!(data.set("subs.twitch", json!(3), "twitch").is_err());
    }

    #[tokio::test]
    async fn set_checks_announces_and_keeps_its_changes() {
        let dir = Dir::new("set");
        let (api, _) = engine(&dir);
        let file = dir.0.join("state").join("providers.json");
        let (api, problems) = api.with_providers_file(file.clone());
        assert!(problems.is_empty());
        let admin = Role::admin();
        let mut events = api.state.events.subscribe();

        for bad in [
            json!({ "chat.twitch": "engine" }),
            json!({ "events.youtube": "nobody-here" }),
            json!({ "events.mixer": "engine" }),
            json!({ "events.twitch": "Bad Id" }),
        ] {
            let r = call(&api, "providers.set", bad.clone(), &admin).await;
            assert_eq!(r["error"]["code"], 400, "{bad}");
        }
        assert!(!file.exists(), "nothing changed, nothing saved");
        // Partly bad: none of it applies.
        let r = call(
            &api,
            "providers.set",
            json!({ "events.youtube": "duplexchat", "chat.youtube": "engine" }),
            &admin,
        )
        .await;
        assert_eq!(r["error"]["code"], 400);
        let r = call(&api, "providers.get", json!(null), &admin).await;
        assert_eq!(r["result"]["events.youtube"], "engine");

        let r = call(
            &api,
            "providers.set",
            json!({ "events.youtube": "duplexchat", "chat.twitch": "off" }),
            &admin,
        )
        .await;
        assert_eq!(r["result"].as_object().unwrap().len(), 8);
        let e = events.try_recv().unwrap();
        assert_eq!(e.event, "providers");
        // Set as duplexchat, kept under its new id.
        assert_eq!(e.data["events.youtube"], "chatwright");
        let e = events.try_recv().unwrap();
        assert_eq!(e.event, "plugin.providers");
        assert_eq!(e.data["id"], "chatwright");
        assert!(
            events.try_recv().is_err(),
            "one plugin.providers per plugin"
        );
        // duplexchat hears its own slots; another plugin and the desk don't hear them.
        let dx = plugin("duplexchat", &["state:read"]);
        assert_eq!(
            crate::ws::for_role(&e, &dx),
            Some(json!({ "providing": ["chat.youtube", "events.youtube"] }))
        );
        assert_eq!(
            crate::ws::for_role(&e, &plugin("other", &["state:read"])),
            None
        );
        assert_eq!(crate::ws::for_role(&e, &admin), None);
        assert_eq!(
            crate::ws::for_role(
                &crate::Event {
                    event: "providers",
                    data: json!({})
                },
                &dx
            ),
            None
        );

        // Kept, and read back over the config at the next start.
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(saved["events.youtube"], "chatwright");
        let dir2 = Dir::new("set2");
        let (again, _) = engine(&dir2);
        let (again, problems) = again.with_providers_file(file);
        assert!(problems.is_empty());
        let r = call(&again, "providers.get", json!(null), &admin).await;
        assert_eq!(r["result"]["events.youtube"], "chatwright");
        assert_eq!(r["result"]["chat.twitch"], "off");

        // Over HTTP too.
        use tower::ServiceExt;
        let res = again
            .router()
            .oneshot(
                axum::http::Request::post("/providers")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(r#"{"chat.twitch":"duplexchat"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), axum::http::StatusCode::OK);
    }
}
