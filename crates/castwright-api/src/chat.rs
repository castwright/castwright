// SPDX-License-Identifier: AGPL-3.0-or-later
//! The chat stream (#237, `docs/plugin-api.md` §8): the engine relays chat that a provider
//! plugin publishes. See [`castwright_core::chat`] for the ring and the limits.
//!
//! - `chat.publish` {event, data} (`chat:publish`): a `chat.*` event from the selected chat
//!   provider for its platform. The caller is the plugin its token was made for. A
//!   well-formed publish the engine won't take answers `{accepted: false, reason}`
//!   (`not-provider`, `too-long`, `rate-limit`) and is counted in `plugin.<id>.dropped`.
//!   Malformed params are a 400.
//! - `chat.get` {limit?} and `GET /chat?limit=` (`chat:read`): `{messages}`, the last
//!   `limit` (default and most 200), oldest first.
//! - Events `chat.message`, `chat.delete`, `chat.delete-user`, `chat.clear`, to `chat:read`
//!   connections. `chat:read` is itself the request for chat text, so no `messages=1`.
//!
//! Chat text is never written to disk or to a log, and never becomes a data key. Who chatted
//! and how many times is, per stream, for the recap ([`crate::recap`], #688).

use std::time::Instant;

use axum::http::StatusCode;
use castwright_core::chat::{ChatEvent, Platform, Published, RING};
use serde::Deserialize;

use crate::auth::Role;
use crate::{ApiError, AppState, Reply};

#[derive(Debug, Default, Deserialize)]
pub(crate) struct GetParams {
    #[serde(default)]
    limit: Option<usize>,
}

impl AppState {
    /// Counts one dropped publish from plugin `id` in `plugin.<id>.dropped`.
    pub(crate) fn count_drop(&self, id: &str) {
        let n = {
            let mut d = self.dropped.lock().unwrap();
            let n = d.entry(id.to_string()).or_insert(0);
            *n += 1;
            *n
        };
        if let Some(data) = &self.data {
            let _ = data.set(&format!("plugin.{id}.dropped"), n.into(), "engine");
        }
    }

    pub(crate) fn chat_publish(&self, p: serde_json::Value, role: &Role) -> Reply {
        let event: ChatEvent = serde_json::from_value(p)
            .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))?;
        // Only a plugin's own token can be a provider; the API token has no plugin id.
        let Some(id) = role.owner() else {
            return Ok(refused("not-provider"));
        };
        let published = self
            .chat
            .lock()
            .unwrap()
            .publish(
                id,
                |p: Platform| self.provides(id, p.slot()),
                event,
                Instant::now(),
            )
            .map_err(|why| ApiError::new(StatusCode::BAD_REQUEST, why))?;
        match published {
            Published::Accepted(events) => {
                for e in events {
                    // A chat vote, when a poll counts them (#443).
                    if let ChatEvent::Message(m) = &e {
                        self.poll_chat(m);
                        // `!clip` from a mod or VIP (#687).
                        self.marker_chat(m);
                        // Who chatted this stream, for the recap (#688). Before points, so a
                        // restart's restore lands before this message's own activity.
                        self.chatters_chat(m);
                        // Viewer points: activity and commands (#684).
                        self.points_chat(m);
                        // `!volts`, `!amps`, `!temp` on a bench stream (#686).
                        self.bench_chat(m);
                        // `!id` on a DJ stream (#685).
                        self.dj_chat(m);
                        // `!bet yes|no <points>` on "Will it live?" (#686).
                        self.predictions_chat(m);
                    }
                    self.emit(e.name(), e.data());
                }
                Ok(serde_json::json!({ "accepted": true }))
            }
            Published::Dropped(r) => {
                self.count_drop(id);
                Ok(refused(r.reason()))
            }
        }
    }

    pub(crate) fn chat_get(&self, p: GetParams) -> Reply {
        let limit = p.limit.unwrap_or(RING).clamp(1, RING);
        let messages = self.chat.lock().unwrap().last(limit);
        Ok(serde_json::json!({ "messages": messages }))
    }
}

fn refused(reason: &str) -> serde_json::Value {
    serde_json::json!({ "accepted": false, "reason": reason })
}

pub(crate) fn routes() -> axum::Router<AppState> {
    use axum::Json;
    use axum::extract::{Query, State};
    use axum::routing::get;
    axum::Router::new().route(
        "/chat",
        get(
            |State(s): State<AppState>, Query(p): Query<GetParams>| async move {
                s.chat_get(p).map(Json)
            },
        ),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use castwright_core::data::{DataStore, Whitelist};
    use castwright_core::plugins::{Providers, Registry};
    use tower::ServiceExt;

    use crate::auth::Role;
    use crate::scopes::Scopes;
    use crate::{Api, Controls};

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

    fn api(providers: &[(&str, &str)]) -> (Api, Arc<DataStore>) {
        let mut p = Providers::default();
        for (slot, v) in providers {
            p.set(slot, v).unwrap();
        }
        let data = Arc::new(DataStore::new(Whitelist::default()));
        let api = Api::new(
            Arc::new(|| serde_json::json!({})),
            Controls {
                plugins: Some(Arc::new(Mutex::new(Registry::new(
                    None,
                    Default::default(),
                    p,
                )))),
                data: Some(data.clone()),
                ..Default::default()
            },
        );
        (api, data)
    }

    fn publish(event: &str, data: serde_json::Value) -> String {
        serde_json::json!({
            "id": 1, "method": "chat.publish", "params": { "event": event, "data": data }
        })
        .to_string()
    }

    fn line(id: &str, platform: &str, user: &str, text: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id, "at": "2026-12-07T20:16:03Z", "platform": platform, "channel": "c",
            "user": { "id": user, "display": user },
            "parts": [{ "type": "text", "text": text }],
            "kind": "chat", "provider": "spoofed"
        })
    }

    #[tokio::test]
    async fn a_provider_s_messages_reach_chat_get_ws_clients_and_get_chat() {
        let (api, _) = api(&[]);
        let s = &api.state;
        let dx = plugin("duplexchat", &["chat:publish", "chat:read"]);
        let mut events = s.events.subscribe();

        let r = s
            .handle(
                &publish("chat.message", line("a", "twitch", "u1", "hi")),
                true,
                &dx,
            )
            .await;
        assert_eq!(r["result"], serde_json::json!({ "accepted": true }));
        let e = events.try_recv().unwrap();
        assert_eq!(e.event, "chat.message");
        assert_eq!(e.data["provider"], "duplexchat");
        assert_eq!(e.data["parts"][0]["text"], "hi");

        let r = s
            .handle(
                &publish("chat.message", line("b", "youtube", "u2", "yo")),
                true,
                &dx,
            )
            .await;
        assert_eq!(r["result"]["accepted"], true);

        let reader = plugin("desk", &["chat:read"]);
        let r = s
            .handle(
                r#"{"id":2,"method":"chat.get","params":{"limit":1}}"#,
                true,
                &reader,
            )
            .await;
        let msgs = r["result"]["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["id"], "b");

        // A chat:read connection hears chat events; one without it doesn't.
        assert!(crate::ws::for_role(&e, &reader).is_some());
        assert!(crate::ws::for_role(&e, &plugin("x", &["events:read", "state:read"])).is_none());

        let res = api
            .router()
            .oneshot(Request::get("/chat?limit=5").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let ids: Vec<_> = json["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["a", "b"]);
    }

    #[tokio::test]
    async fn deletes_and_clears_go_out_and_edit_the_ring() {
        let (api, _) = api(&[]);
        let s = &api.state;
        let dx = plugin("duplexchat", &["chat:publish", "chat:read"]);
        for (id, user) in [("1", "a"), ("2", "b"), ("3", "b")] {
            s.handle(
                &publish("chat.message", line(id, "twitch", user, "x")),
                true,
                &dx,
            )
            .await;
        }
        let mut events = s.events.subscribe();
        let r = s
            .handle(
                &publish(
                    "chat.delete",
                    serde_json::json!({ "platform": "twitch", "id": "1" }),
                ),
                true,
                &dx,
            )
            .await;
        assert_eq!(r["result"]["accepted"], true);
        let e = events.try_recv().unwrap();
        assert_eq!((e.event, e.data["id"].as_str()), ("chat.delete", Some("1")));
        s.handle(
            &publish(
                "chat.delete-user",
                serde_json::json!({ "platform": "twitch", "user": { "id": "b" } }),
            ),
            true,
            &dx,
        )
        .await;
        assert_eq!(events.try_recv().unwrap().event, "chat.delete-user");
        let r = s.handle(r#"{"id":2,"method":"chat.get"}"#, true, &dx).await;
        assert_eq!(r["result"]["messages"], serde_json::json!([]));
        s.handle(&publish("chat.clear", serde_json::json!({})), true, &dx)
            .await;
        let e = events.try_recv().unwrap();
        assert_eq!(
            (e.event, e.data.clone()),
            ("chat.clear", serde_json::json!({}))
        );
    }

    #[tokio::test]
    async fn a_non_provider_is_refused_and_counted() {
        // YouTube chat comes from someone else.
        let (api, data) = api(&[("chat.youtube", "ytchat")]);
        let s = &api.state;
        let dx = plugin("duplexchat", &["chat:publish"]);
        let r = s
            .handle(
                &publish("chat.message", line("y", "youtube", "u", "x")),
                true,
                &dx,
            )
            .await;
        assert_eq!(
            r["result"],
            serde_json::json!({ "accepted": false, "reason": "not-provider" })
        );
        assert_eq!(
            data.get("plugin.duplexchat.dropped").unwrap().value,
            serde_json::json!(1)
        );
        // Without the scope it's a 403, not a drop.
        let r = s
            .handle(
                &publish("chat.message", line("y", "youtube", "u", "x")),
                true,
                &plugin("ytchat", &["chat:read"]),
            )
            .await;
        assert_eq!(r["error"]["code"], 403);
        // The API token isn't a plugin, so it's no provider either; nothing to count.
        let r = s
            .handle(
                &publish("chat.message", line("y", "twitch", "u", "x")),
                true,
                &Role::admin(),
            )
            .await;
        assert_eq!(r["result"]["reason"], "not-provider");
        // Malformed is a 400 and isn't counted.
        let r = s
            .handle(
                &publish("chat.message", serde_json::json!({ "id": "x" })),
                true,
                &dx,
            )
            .await;
        assert_eq!(r["error"]["code"], 400);
        assert_eq!(
            data.get("plugin.duplexchat.dropped").unwrap().value,
            serde_json::json!(1)
        );
        let r = s
            .handle(r#"{"id":2,"method":"chat.get"}"#, true, &Role::admin())
            .await;
        assert_eq!(r["result"]["messages"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn over_the_rate_is_dropped_and_counted() {
        let (api, data) = api(&[]);
        let s = &api.state;
        let dx = plugin("duplexchat", &["chat:publish"]);
        let mut accepted = 0;
        let mut dropped = 0;
        // Far more than 50 in well under a second.
        for i in 0..80 {
            let r = s
                .handle(
                    &publish("chat.message", line(&i.to_string(), "twitch", "u", "x")),
                    true,
                    &dx,
                )
                .await;
            match r["result"]["reason"].as_str() {
                None => accepted += 1,
                Some("rate-limit") => dropped += 1,
                Some(other) => panic!("{other}"),
            }
        }
        assert!((50..=55).contains(&accepted), "{accepted}");
        assert_eq!(accepted + dropped, 80);
        assert_eq!(
            data.get("plugin.duplexchat.dropped").unwrap().value,
            serde_json::json!(dropped)
        );
        // Chat never becomes a data key: only the counter is there.
        let keys: Vec<_> = data.all().into_keys().collect();
        assert_eq!(keys, ["plugin.duplexchat.dropped"]);
    }

    /// #529: the engine's YouTube chat feed reaches `chat:feed:youtube` connections only, and
    /// never the chat stream (the provider still decides what's published there).
    #[tokio::test]
    async fn the_youtube_chat_feed_reaches_only_its_scope() {
        let (api, _) = api(&[]);
        let s = &api.state;
        let mut events = s.events.subscribe();
        let m = serde_json::json!({
            "id": "LCC.1", "at": "2026-12-07T20:16:03Z", "platform": "youtube", "video": "V",
            "user": { "id": "UCx", "display": "X", "roles": [] },
            "parts": [{ "type": "text", "text": "hi" }], "kind": "chat", "type": "textMessageEvent"
        });
        api.youtube_chat_feed("chat.youtube.message", m.clone());
        api.youtube_chat_feed("chat.youtube.feed", serde_json::json!({"state": "reading"}));
        api.youtube_chat_feed("chat.message", m.clone());
        api.youtube_chat_feed("anything", m.clone());
        let e = events.try_recv().unwrap();
        assert_eq!((e.event, &e.data), ("chat.youtube.message", &m));
        let state = events.try_recv().unwrap();
        assert_eq!(state.event, "chat.youtube.feed");
        assert!(events.try_recv().is_err(), "other names are dropped");

        let feed = plugin("duplexchat", &["chat:publish", "chat:feed:youtube"]);
        assert_eq!(crate::ws::for_role(&e, &feed), Some(m));
        assert!(crate::ws::for_role(&state, &feed).is_some());
        for other in [
            plugin("desk", &["chat:read"]),
            plugin(
                "x",
                &["events:read", "state:read", "events:publish:youtube"],
            ),
        ] {
            assert!(crate::ws::for_role(&e, &other).is_none());
            assert!(crate::ws::for_role(&state, &other).is_none());
        }
        let r = s
            .handle(r#"{"id":2,"method":"chat.get"}"#, true, &feed)
            .await;
        assert_eq!(r["error"]["code"], 403, "the feed isn't chat:read");
        let r = s
            .handle(r#"{"id":3,"method":"chat.get"}"#, true, &Role::admin())
            .await;
        assert_eq!(r["result"]["messages"], serde_json::json!([]));
    }
}
