// SPDX-License-Identifier: AGPL-3.0-or-later
//! Plugin connections (#235, `docs/plugin-api.md` §4): `plugin.hello`, and the one socket
//! per plugin that said it.
//!
//! A plugin opens `/ws` with its plugin token (an extra token whose id is the plugin's id,
//! [`crate::tokens`]) and sends `plugin.hello {id, version, api, base_url?, provides?}`
//! first. Until some connection of that plugin has said hello, anything else it sends is a
//! 403, and it doesn't get the desk's `hello` snapshot. The engine answers
//! `{api, api_versions, engine: {version}, granted, providing}`, or refuses with 400
//! (params), 403 (not this plugin's token) or 409 (version, provides, grant, state, api, or
//! already connected) and closes the socket.
//!
//! The engine's plugin supervisor reads [`PluginLinks`] to see who's connected, and sends
//! `plugin.shutdown` and hang-ups down the hello'd socket. Nothing here moves a plugin
//! through its states: the supervisor does, from what it sees here.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use castwright_core::plugins::{API_MAJORS, State, canonical_plugin_id as key, same_plugin};
use serde::{Deserialize, Serialize};

use crate::auth::{Role, Who};
use crate::{ApiError, AppState};

/// What a plugin offers on this run: ids from its manifest's `[provides]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HelloProvides {
    #[serde(default)]
    pub sources: Vec<String>,
    #[serde(default)]
    pub docks: Vec<String>,
    #[serde(default)]
    pub actions: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HelloParams {
    id: String,
    version: String,
    api: String,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    provides: HelloProvides,
}

/// An action a connected plugin offers: its manifest entry, with its params schema read
/// from the plugin's folder at hello (#236).
#[derive(Debug, Clone, PartialEq)]
pub struct OfferedAction {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    /// The params schema, inlined. `None`: it takes no params schema, anything goes.
    pub params: Option<serde_json::Value>,
}

impl OfferedAction {
    /// One entry of `plugins.list`'s and `plugins.actions`' `actions`.
    pub fn to_json(&self) -> serde_json::Value {
        let mut v = serde_json::json!({ "id": self.id, "name": self.name });
        if let Some(d) = &self.description {
            v["description"] = d.as_str().into();
        }
        if let Some(p) = &self.params {
            v["params"] = p.clone();
        }
        v
    }
}

/// A plugin that said hello and is still connected.
#[derive(Debug, Clone, PartialEq)]
pub struct Connected {
    /// This connection's number; a reconnect gets a new one.
    pub conn: u64,
    pub version: String,
    pub api: String,
    pub base_url: Option<String>,
    pub provides: HelloProvides,
    /// The actions in `provides.actions`, in that order, with their schemas.
    pub actions: Vec<OfferedAction>,
}

/// Why a plugin is being stopped: `plugin.shutdown`'s `reason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownReason {
    EngineExit,
    Disabled,
    Restart,
    Revoked,
    Update,
}

impl ShutdownReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EngineExit => "engine-exit",
            Self::Disabled => "disabled",
            Self::Restart => "restart",
            Self::Revoked => "revoked",
            Self::Update => "update",
        }
    }
}

/// What the supervisor asks of a plugin's socket.
#[derive(Debug)]
pub(crate) enum LinkCmd {
    Shutdown {
        reason: ShutdownReason,
        grace: Duration,
    },
    Close,
    /// Sends `plugin.action {call_id, action, params, timeout_ms, trigger?}` (#236). `trigger`
    /// is set when an event rule fired the call (#683).
    Action {
        call_id: String,
        action: String,
        params: serde_json::Value,
        timeout: Duration,
        trigger: Option<serde_json::Value>,
    },
}

/// What a plugin answered an action call with: its `result`, or its own error.
pub(crate) type CallAnswer = Result<serde_json::Value, ApiError>;

/// An action call waiting for `plugin.action.result`.
struct Pending {
    plugin: String,
    conn: u64,
    tx: tokio::sync::oneshot::Sender<CallAnswer>,
}

struct Link {
    info: Connected,
    tx: tokio::sync::mpsc::UnboundedSender<LinkCmd>,
}

#[derive(Default)]
struct Inner {
    next: u64,
    live: HashMap<String, Link>,
    /// Hellos accepted per plugin, ever: a supervisor that saw `n` and now sees more, with
    /// nobody connected, knows a socket came and went between two looks.
    hellos: HashMap<String, u64>,
    /// Action calls waiting for an answer, by `call_id`.
    calls: HashMap<String, Pending>,
    next_call: u64,
}

/// Every plugin's hello'd connection. Cheap to clone; clones share.
#[derive(Clone, Default)]
pub struct PluginLinks(Arc<Mutex<Inner>>);

impl PluginLinks {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    // Connections are kept under the id a plugin goes by now, so `duplexchat` and
    // `chatwright` reach the same one through a rename.

    /// The plugin's connection, if it said hello and is still there.
    pub fn connected(&self, id: &str) -> Option<Connected> {
        self.lock().live.get(key(id)).map(|l| l.info.clone())
    }

    /// How many hellos from this plugin were accepted since the engine started.
    pub fn hellos(&self, id: &str) -> u64 {
        self.lock().hellos.get(key(id)).copied().unwrap_or(0)
    }

    /// Sends `plugin.shutdown {reason, grace_ms}` down its socket. `false`: not connected.
    pub fn shutdown(&self, id: &str, reason: ShutdownReason, grace: Duration) -> bool {
        self.lock()
            .live
            .get(key(id))
            .is_some_and(|l| l.tx.send(LinkCmd::Shutdown { reason, grace }).is_ok())
    }

    /// Hangs up its socket. `false`: not connected.
    pub fn close(&self, id: &str) -> bool {
        self.lock()
            .live
            .get(key(id))
            .is_some_and(|l| l.tx.send(LinkCmd::Close).is_ok())
    }

    fn attach(
        &self,
        id: &str,
        mut info: Connected,
    ) -> Result<(u64, tokio::sync::mpsc::UnboundedReceiver<LinkCmd>), ApiError> {
        let id = key(id);
        let mut inner = self.lock();
        if inner.live.contains_key(id) {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                format!("`{id}` is already connected; one connection per plugin says hello"),
            ));
        }
        inner.next += 1;
        info.conn = inner.next;
        let conn = info.conn;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        inner.live.insert(id.to_string(), Link { info, tx });
        *inner.hellos.entry(id.to_string()).or_default() += 1;
        Ok((conn, rx))
    }

    /// The hello'd socket `conn` closed. Its calls still waiting get nothing: their callers
    /// see the sender gone and answer 504.
    pub(crate) fn detach(&self, id: &str, conn: u64) {
        let id = key(id);
        let mut inner = self.lock();
        if inner.live.get(id).is_some_and(|l| l.info.conn == conn) {
            inner.live.remove(id);
        }
        inner
            .calls
            .retain(|_, c| !(c.plugin == id && c.conn == conn));
    }

    /// Sends `action` down the plugin's socket as a new call and hands back where its answer
    /// will arrive, with the call's id. `None`: the plugin isn't connected. `trigger`: the
    /// event rule that fired it, if one did (#683).
    pub(crate) fn call(
        &self,
        id: &str,
        action: &str,
        params: serde_json::Value,
        timeout: Duration,
        trigger: Option<serde_json::Value>,
    ) -> Option<(String, tokio::sync::oneshot::Receiver<CallAnswer>)> {
        let id = key(id);
        let mut inner = self.lock();
        inner.next_call += 1;
        let call_id = format!("c-{:x}", inner.next_call);
        let link = inner.live.get(id)?;
        let conn = link.info.conn;
        link.tx
            .send(LinkCmd::Action {
                call_id: call_id.clone(),
                action: action.to_string(),
                params,
                timeout,
                trigger,
            })
            .ok()?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        inner.calls.insert(
            call_id.clone(),
            Pending {
                plugin: id.to_string(),
                conn,
                tx,
            },
        );
        Some((call_id, rx))
    }

    /// Forgets a call nobody waits for any more (it timed out).
    pub(crate) fn forget(&self, call_id: &str) {
        self.lock().calls.remove(call_id);
    }

    /// `plugin.action.result` from plugin `id`: hands the answer to the waiting caller.
    /// `false`: no such call of this plugin's is waiting (it was answered, timed out, or
    /// isn't this plugin's).
    pub(crate) fn answer(&self, id: &str, call_id: &str, answer: CallAnswer) -> bool {
        let id = key(id);
        let mut inner = self.lock();
        if !inner.calls.get(call_id).is_some_and(|c| c.plugin == id) {
            return false;
        }
        let Some(c) = inner.calls.remove(call_id) else {
            return false;
        };
        c.tx.send(answer).is_ok()
    }
}

/// Running plugins' `base_url`s for `plugin://` URLs (#239), read live from the hello'd
/// connections: a source that loads after the plugin came back gets its new address. A
/// renamed plugin answers to its old id too (`plugin://duplexchat/…` finds chatwright).
#[derive(Clone)]
pub struct PluginUrls {
    pub(crate) plugins: Option<crate::SharedPlugins>,
    pub(crate) links: PluginLinks,
}

impl castwright_core::plugin_url::BaseUrls for PluginUrls {
    fn base_url(&self, plugin: &str) -> Result<String, String> {
        if let Some(c) = self.links.connected(plugin) {
            return c.base_url.ok_or_else(|| {
                format!("plugin `{plugin}` serves no pages (its hello has no `base_url`)")
            });
        }
        let state = self.plugins.as_ref().and_then(|r| {
            let r = r.lock().unwrap_or_else(|e| e.into_inner());
            r.get(plugin).map(|p| p.state)
        });
        Err(match state {
            None => format!("no plugin `{plugin}` is installed"),
            Some(s) => format!("plugin `{plugin}` isn't running ({})", s.as_str()),
        })
    }
}

/// A source a running plugin offers, for `catalog.get`'s add-source menu (#239).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PluginSource {
    pub plugin: String,
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<[u32; 2]>,
    /// `plugin://<plugin>/<path>`: what a browser source stores.
    pub url: String,
}

/// Every connected plugin's sources: the ones its hello offers, in manifest order.
pub(crate) fn running_sources(
    plugins: Option<&crate::SharedPlugins>,
    links: &PluginLinks,
) -> Vec<PluginSource> {
    let Some(plugins) = plugins else {
        return Vec::new();
    };
    let r = plugins.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = Vec::new();
    for p in r.plugins() {
        let (Some(m), Some(c)) = (&p.manifest, links.connected(&p.id)) else {
            continue;
        };
        for s in &m.provides.sources {
            if c.provides.sources.iter().any(|id| id == &s.id) {
                out.push(PluginSource {
                    plugin: p.id.clone(),
                    id: s.id.clone(),
                    name: s.name.clone(),
                    size: s.size,
                    url: castwright_core::plugin_url::url(&p.id, &s.path),
                });
            }
        }
    }
    out
}

/// `http://127.0.0.1:<port>`, `http://[::1]:<port>` or `http://localhost:<port>`, with an
/// optional trailing `/`: the only base URLs v1 takes.
fn loopback_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    let (host, port) = match rest.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && !h.ends_with(':') => (h, Some(p)),
        _ => (rest, None),
    };
    let port_ok =
        port.is_none_or(|p| !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit()));
    port_ok && matches!(host, "127.0.0.1" | "[::1]" | "localhost")
}

fn conflict(message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::CONFLICT, message)
}

/// A hello the engine took: its answer, and the socket's link to the supervisor.
pub(crate) struct Accepted {
    pub(crate) id: String,
    pub(crate) conn: u64,
    pub(crate) rx: tokio::sync::mpsc::UnboundedReceiver<LinkCmd>,
    pub(crate) answer: serde_json::Value,
}

impl AppState {
    /// The plugin a role's token belongs to: an extra token whose id is a plugin with a
    /// readable manifest. Such a token has to say `plugin.hello` before anything else.
    pub(crate) fn plugin_of(&self, role: &Role) -> Option<String> {
        let id = role.owner()?;
        let registry = self.plugins.as_ref()?.lock().unwrap();
        registry
            .get(id)
            .filter(|p| p.manifest.is_some())
            .map(|p| p.id.clone())
    }

    /// `plugin.hello`, checked against the manifest, the grant and the token.
    pub(crate) fn plugin_hello(
        &self,
        role: &Role,
        p: serde_json::Value,
    ) -> Result<Accepted, ApiError> {
        let Who::Token { id: token_id, .. } = &role.who else {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "`plugin.hello` needs a plugin token",
            ));
        };
        let p: HelloParams = serde_json::from_value(p)
            .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))?;
        // A token made under a renamed plugin's old id still serves it.
        if !same_plugin(&p.id, token_id) {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                format!("this token was made for `{token_id}`, not `{}`", p.id),
            ));
        }
        let (answer, info) = {
            let Some(registry) = &self.plugins else {
                return Err(ApiError::new(
                    StatusCode::FORBIDDEN,
                    format!("`{}` isn't a plugin here", p.id),
                ));
            };
            let registry = registry.lock().unwrap();
            let Some(plugin) = registry.get(&p.id) else {
                return Err(ApiError::new(
                    StatusCode::FORBIDDEN,
                    format!("`{}` isn't a plugin here", p.id),
                ));
            };
            let Some(m) = &plugin.manifest else {
                return Err(conflict(format!(
                    "`{}`'s manifest is broken: {}",
                    p.id,
                    plugin.reason.as_deref().unwrap_or("see the plugin manager")
                )));
            };
            match plugin.state {
                State::Found => return Err(conflict(format!("`{}` isn't enabled", p.id))),
                State::Invalid | State::NeedsApproval => {
                    return Err(conflict(format!(
                        "`{}` is {}: {}",
                        p.id,
                        plugin.state.as_str(),
                        plugin.reason.as_deref().unwrap_or("see the plugin manager")
                    )));
                }
                _ => {}
            }
            if p.version != m.version {
                return Err(conflict(format!(
                    "this is version {}, but the manifest says {}; rescan the plugins folder",
                    p.version, m.version
                )));
            }
            if !API_MAJORS.contains(&p.api.as_str()) {
                let mut e = conflict(format!(
                    "plugin API {} isn't supported here; this engine speaks {}",
                    p.api,
                    API_MAJORS.join(", ")
                ));
                e.data = Some(serde_json::json!({ "api_versions": API_MAJORS }));
                return Err(e);
            }
            if let Some(url) = &p.base_url
                && !loopback_url(url)
            {
                return Err(ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "`base_url` must be http://127.0.0.1, http://[::1] or http://localhost, \
                     with a port",
                ));
            }
            let health = m.run.as_ref().and_then(|r| r.health.as_ref()).is_some();
            let serves = !p.provides.sources.is_empty() || !p.provides.docks.is_empty();
            if p.base_url.is_none() && (serves || health) {
                return Err(ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "`base_url` is needed to offer sources or docks, or to be health-checked",
                ));
            }
            let lists = [
                (
                    "sources",
                    &p.provides.sources,
                    m.provides.sources.iter().map(|e| &e.id).collect::<Vec<_>>(),
                    "sources:provide",
                ),
                (
                    "docks",
                    &p.provides.docks,
                    m.provides.docks.iter().map(|e| &e.id).collect(),
                    "docks:provide",
                ),
                (
                    "actions",
                    &p.provides.actions,
                    m.provides.actions.iter().map(|e| &e.id).collect(),
                    "actions:provide",
                ),
            ];
            for (what, asked, has, scope) in lists {
                if let Some(x) = asked.iter().find(|x| !has.contains(x)) {
                    return Err(conflict(format!(
                        "`provides.{what}` names `{x}`, which the manifest doesn't"
                    )));
                }
                if !asked.is_empty() && !plugin.granted.iter().any(|g| g == scope) {
                    return Err(conflict(format!(
                        "offering {what} needs `{scope}`, which wasn't granted"
                    )));
                }
            }
            let actions = crate::actions::offered(&plugin.dir, m, &p.provides.actions)?;
            let answer = serde_json::json!({
                "api": p.api,
                "api_versions": API_MAJORS,
                "engine": { "version": castwright_core::VERSION },
                "granted": plugin.granted,
                "providing": registry.providers().providing(&p.id),
            });
            let info = Connected {
                conn: 0,
                version: p.version.clone(),
                api: p.api.clone(),
                base_url: p.base_url.clone(),
                provides: p.provides.clone(),
                actions,
            };
            (answer, info)
        };
        let (conn, rx) = self.links.attach(&p.id, info)?;
        tracing::info!(plugin = %p.id, version = %p.version, conn, "plugin said hello");
        Ok(Accepted {
            id: p.id,
            conn,
            rx,
            answer,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_urls_are_loopback_only() {
        for good in [
            "http://127.0.0.1:3131",
            "http://127.0.0.1:3131/",
            "http://[::1]:8080",
            "http://localhost:1",
            "http://localhost",
        ] {
            assert!(loopback_url(good), "{good}");
        }
        for bad in [
            "https://127.0.0.1:3131",
            "http://192.168.1.2:3131",
            "http://127.0.0.1:3131/overlay",
            "http://127.0.0.1:",
            "http://127.0.0.1:123456",
            "http://evil.com#@127.0.0.1:1",
            "http://localhost.evil.com:1",
            "http://::1:80",
        ] {
            assert!(!loopback_url(bad), "{bad}");
        }
    }

    #[test]
    fn one_connection_per_plugin() {
        let links = PluginLinks::default();
        let info = Connected {
            conn: 0,
            version: "1.0.0".into(),
            api: "1".into(),
            base_url: None,
            provides: HelloProvides::default(),
            actions: Vec::new(),
        };
        let (a, mut rx) = links.attach("echo", info.clone()).unwrap();
        assert_eq!(links.attach("echo", info.clone()).unwrap_err().code, 409);
        assert_eq!(links.connected("echo").unwrap().conn, a);
        assert!(links.shutdown("echo", ShutdownReason::Restart, Duration::from_secs(2)));
        assert!(matches!(
            rx.try_recv(),
            Ok(LinkCmd::Shutdown {
                reason: ShutdownReason::Restart,
                ..
            })
        ));
        // A stale detach (an old connection) leaves the current one alone.
        links.detach("echo", a + 100);
        assert!(links.connected("echo").is_some());
        links.detach("echo", a);
        assert!(links.connected("echo").is_none());
        assert!(!links.close("echo"));
        let (b, _rx) = links.attach("echo", info).unwrap();
        assert!(b > a);
        assert_eq!(links.hellos("echo"), 2);
    }

    fn echo_registry() -> (crate::SharedPlugins, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "cw-plugin-urls-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let echo = dir.join("echo");
        std::fs::create_dir_all(&echo).unwrap();
        std::fs::write(
            echo.join(castwright_core::plugins::MANIFEST),
            r#"id = "echo"
name = "Echo"
version = "0.1.0"
api = "1"
permissions = ["sources:provide"]
[provides]
sources = [
  { id = "card", name = "Echo card", path = "/card", size = [480, 120] },
  { id = "other", name = "Not offered this run", path = "/other" },
]
"#,
        )
        .unwrap();
        let reg = castwright_core::plugins::Registry::new(
            Some(dir.clone()),
            Default::default(),
            Default::default(),
        );
        (Arc::new(Mutex::new(reg)), dir)
    }

    fn hello(base_url: &str) -> Connected {
        Connected {
            conn: 0,
            version: "0.1.0".into(),
            api: "1".into(),
            base_url: Some(base_url.into()),
            provides: HelloProvides {
                sources: vec!["card".into()],
                ..Default::default()
            },
            actions: Vec::new(),
        }
    }

    #[test]
    fn plugin_urls_follow_the_hello() {
        use castwright_core::plugin_url::{BaseUrls, resolve};
        let (reg, dir) = echo_registry();
        let links = PluginLinks::default();
        let urls = PluginUrls {
            plugins: Some(reg),
            links: links.clone(),
        };
        // Installed, not running.
        let e = resolve("plugin://echo/card", Some(&urls)).unwrap_err();
        assert!(e.contains("isn't running (found)"), "{e}");
        // Unknown plugin.
        let e = urls.base_url("duplexchat").unwrap_err();
        assert_eq!(e, "no plugin `duplexchat` is installed");
        // Running on one port, then back on another.
        let (a, _rx) = links
            .attach("echo", hello("http://127.0.0.1:3131"))
            .unwrap();
        assert_eq!(
            resolve("plugin://echo/card?x=1", Some(&urls)).unwrap(),
            "http://127.0.0.1:3131/card?x=1"
        );
        links.detach("echo", a);
        assert!(resolve("plugin://echo/card", Some(&urls)).is_err());
        let (_b, _rx) = links
            .attach("echo", hello("http://127.0.0.1:3132/"))
            .unwrap();
        assert_eq!(
            resolve("plugin://echo/card", Some(&urls)).unwrap(),
            "http://127.0.0.1:3132/card"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn running_sources_are_what_the_hello_offers() {
        let (reg, dir) = echo_registry();
        let links = PluginLinks::default();
        assert!(running_sources(Some(&reg), &links).is_empty());
        let (_a, _rx) = links
            .attach("echo", hello("http://127.0.0.1:3131"))
            .unwrap();
        assert_eq!(
            running_sources(Some(&reg), &links),
            vec![PluginSource {
                plugin: "echo".into(),
                id: "card".into(),
                name: "Echo card".into(),
                size: Some([480, 120]),
                url: "plugin://echo/card".into(),
            }]
        );
        assert!(running_sources(None, &links).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// duplexchat became chatwright in its 2.0.0 (castwright/duplexchat#210). For one release the
/// engine takes the old id wherever it looks one up, and an upgrade in place keeps working.
#[cfg(test)]
mod renamed {
    use std::path::{Path, PathBuf};

    use castwright_core::data::DataStore;
    use castwright_core::plugins::{MANIFEST, PluginConfig, Registry};
    use serde_json::json;

    use super::*;
    use crate::{Api, Controls};

    const PERMISSIONS: &str =
        r#"["chat:publish", "state:read", "sources:provide", "data:write:own"]"#;

    fn manifest(id: &str, version: &str) -> String {
        format!(
            "id = \"{id}\"\nname = \"{id}\"\nversion = \"{version}\"\napi = \"1\"\n\
             permissions = {PERMISSIONS}\n\
             [provides]\nsources = [{{ id = \"overlay\", name = \"Chat overlay\", path = \"/overlay\" }}]\n"
        )
    }

    struct Dir(PathBuf);
    impl Dir {
        fn new(name: &str) -> Self {
            let d = std::env::temp_dir().join(format!(
                "cw-renamed-{name}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&d).unwrap();
            Self(d)
        }
        /// Installs `text` as the manifest in `plugins/duplexchat/`, the folder it always had.
        fn install(&self, text: &str) -> PathBuf {
            let folder = self.0.join("plugins").join("duplexchat");
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join(MANIFEST), text).unwrap();
            self.0.join("plugins")
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The grant duplexchat 1.x was given, under its old id.
    fn old_grant() -> BTreeMapConfigs {
        let mut c = BTreeMapConfigs::new();
        c.insert(
            "duplexchat".into(),
            PluginConfig {
                enabled: true,
                granted: serde_json::from_str(PERMISSIONS).unwrap(),
                asked: None,
                token: Some("duplexchat".into()),
            },
        );
        c
    }
    type BTreeMapConfigs = std::collections::BTreeMap<String, PluginConfig>;

    fn api(plugins: &Path, data: Arc<DataStore>) -> Api {
        let reg = Registry::new(Some(plugins.to_path_buf()), old_grant(), Default::default());
        Api::new(
            Arc::new(|| json!({})),
            Controls {
                plugins: Some(Arc::new(Mutex::new(reg))),
                data: Some(data),
                ..Default::default()
            },
        )
    }

    /// The token made for duplexchat 1.x, attached, before the rename.
    fn old_token(api: &Api) -> Role {
        let params: crate::tokens::CreateParams =
            serde_json::from_value(json!({ "id": "duplexchat", "scopes": serde_json::from_str::<serde_json::Value>(PERMISSIONS).unwrap() }))
                .unwrap();
        let secret = api.state.tokens.create(params).unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string();
        Role::token(api.state.tokens.find(&secret).unwrap(), false)
    }

    fn hello(id: &str, version: &str) -> serde_json::Value {
        json!({
            "id": id, "version": version, "api": "1", "base_url": "http://127.0.0.1:3131",
            "provides": { "sources": ["overlay"] }
        })
    }

    #[test]
    fn a_duplexchat_grant_and_token_serve_chatwright_without_a_new_prompt() {
        let dir = Dir::new("grant");
        let plugins = dir.install(&manifest("chatwright", "2.0.0"));
        let api = api(&plugins, Arc::default());
        let s = &api.state;
        {
            let r = s.plugins.as_ref().unwrap().lock().unwrap();
            let p = r.get("chatwright").unwrap();
            assert_eq!(p.state, State::Enabled, "{:?}", p.reason);
            assert_eq!(p.granted.len(), 4, "the old grant holds");
        }
        let role = old_token(&api);
        assert_eq!(role.owner(), Some("duplexchat"));
        assert_eq!(s.plugin_of(&role).as_deref(), Some("chatwright"));
        // The old token says hello as chatwright, and writes chatwright's keys.
        let accepted = s.plugin_hello(&role, hello("chatwright", "2.0.0")).unwrap();
        assert_eq!(accepted.id, "chatwright");
        assert_eq!(accepted.answer["granted"].as_array().unwrap().len(), 4);
        assert_eq!(
            accepted.answer["providing"],
            json!(["chat.twitch", "chat.youtube"])
        );
        assert!(role.may_write_key("plugin.chatwright.viewers"));
        assert!(role.may_write_key("plugin.duplexchat.viewers"));
        assert!(!role.may_write_key("plugin.other.viewers"));
        assert_eq!(s.tokens.id_for("chatwright").as_deref(), Some("duplexchat"));
        // A token for some other plugin still can't.
        let e = s
            .plugin_hello(
                &Role::token(
                    crate::tokens::Found {
                        id: "echo".into(),
                        hash: "h".into(),
                        scopes: crate::scopes::Scopes::of(["chat:publish"]),
                    },
                    false,
                ),
                hello("chatwright", "2.0.0"),
            )
            .err()
            .unwrap();
        assert_eq!(e.code, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn a_kept_duplexchat_grant_is_read_and_written_back_as_chatwright() {
        let dir = Dir::new("kept");
        let plugins = dir.install(&manifest("chatwright", "2.0.0"));
        let reg = Registry::new(Some(plugins), Default::default(), Default::default());
        let api = Api::new(
            Arc::new(|| json!({})),
            Controls {
                plugins: Some(Arc::new(Mutex::new(reg))),
                ..Default::default()
            },
        );
        let file = dir.0.join("plugins.json");
        std::fs::write(
            &file,
            json!({ "duplexchat": { "enabled": true, "granted": serde_json::from_str::<serde_json::Value>(PERMISSIONS).unwrap() } })
                .to_string(),
        )
        .unwrap();
        let (api, problems) = api.with_plugins_file(file.clone());
        assert!(problems.is_empty(), "{problems:?}");
        let s = &api.state;
        {
            let r = s.plugins.as_ref().unwrap().lock().unwrap();
            assert_eq!(r.get("chatwright").unwrap().state, State::Enabled);
        }
        // The next change writes the new id.
        s.plugins_disable("duplexchat").await.unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert!(saved.get("chatwright").is_some(), "{saved}");
        assert!(saved.get("duplexchat").is_none(), "{saved}");
    }

    #[test]
    fn a_duplexchat_scene_url_resolves_to_chatwright_s_port() {
        use castwright_core::plugin_url::resolve;
        let dir = Dir::new("url");
        let plugins = dir.install(&manifest("chatwright", "2.0.0"));
        let api = api(&plugins, Arc::default());
        let role = old_token(&api);
        let accepted = api
            .state
            .plugin_hello(&role, hello("chatwright", "2.0.0"))
            .unwrap();
        let urls = api.plugin_urls();
        assert_eq!(
            resolve("plugin://duplexchat/overlay?size=22", Some(&urls)).unwrap(),
            "http://127.0.0.1:3131/overlay?size=22"
        );
        assert_eq!(
            resolve("plugin://chatwright/overlay", Some(&urls)).unwrap(),
            "http://127.0.0.1:3131/overlay"
        );
        // And the other way: duplexchat 1.x, not yet upgraded, serves chatwright's URLs.
        api.state.links.detach("chatwright", accepted.conn);
        dir.install(&manifest("duplexchat", "1.4.0"));
        api.state.plugins.as_ref().unwrap().lock().unwrap().rescan();
        api.state
            .plugin_hello(&role, hello("duplexchat", "1.4.0"))
            .unwrap();
        assert_eq!(
            resolve("plugin://chatwright/overlay", Some(&urls)).unwrap(),
            "http://127.0.0.1:3131/overlay"
        );
    }

    #[tokio::test]
    async fn duplexchat_data_keys_are_copied_once_chatwright_is_found() {
        let dir = Dir::new("data");
        let plugins = dir.install(&manifest("duplexchat", "1.4.0"));
        let data = Arc::new(DataStore::default());
        let api = api(&plugins, data.clone());
        data.set("plugin.duplexchat.viewers", json!(12), "plugin:duplexchat")
            .unwrap();
        data.set("plugin.duplexchat.chatters", json!(3), "plugin:duplexchat")
            .unwrap();
        data.set("plugin.chatwright.chatters", json!(5), "plugin:chatwright")
            .unwrap();
        // Still duplexchat: nothing to copy.
        api.state.plugins_rescan().await.unwrap();
        assert!(data.get("plugin.chatwright.viewers").is_none());

        // Upgraded in place; the next scan finds chatwright.
        dir.install(&manifest("chatwright", "2.0.0"));
        api.state.plugins_rescan().await.unwrap();
        let v = data.get("plugin.chatwright.viewers").unwrap();
        assert_eq!(v.value, json!(12));
        assert_eq!(
            data.get("plugin.chatwright.chatters").unwrap().value,
            json!(5),
            "a key chatwright has already isn't overwritten"
        );
        assert_eq!(
            data.get("plugin.duplexchat.viewers").unwrap().value,
            json!(12),
            "copied, not moved"
        );
        // Once: a key set under the old id later isn't copied again.
        data.set("plugin.duplexchat.late", json!(1), "plugin:duplexchat")
            .unwrap();
        api.state.plugins_rescan().await.unwrap();
        assert!(data.get("plugin.chatwright.late").is_none());
    }
}
