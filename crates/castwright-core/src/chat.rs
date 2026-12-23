// SPDX-License-Identifier: AGPL-3.0-or-later
//! The chat stream (#237, `docs/plugin-api.md` §8). The engine relays chat; it never reads
//! it. A provider plugin (duplexchat by default) publishes [`ChatEvent`]s, and the engine
//! keeps the last [`RING`] messages in memory for clients that connect late.
//!
//! **Chat text never touches the disk or a log.** Nothing here implements `Display`, the ring
//! lives in memory only, and a restart forgets it. Who chatted and how many times is counted
//! per stream, never what they said ([`crate::chatters`], #688). Chat text isn't a data key either, so no
//! native on-air source can show it.
//!
//! Limits, per message: [`MAX_TEXT`] bytes of text across its parts and [`MAX_PARTS`] parts.
//! Per provider: [`RATE`] publishes a second. Over a limit isn't an error: the publish is
//! refused with a [`Refused`] reason, and the API counts it in `plugin.<id>.dropped`.

use std::collections::{BTreeMap, VecDeque};
use std::time::Instant;

use serde::{Deserialize, Serialize};

/// How many messages the engine keeps.
pub const RING: usize = 200;
/// The most text a message may carry, in bytes, across all its parts.
pub const MAX_TEXT: usize = 2048;
/// The most parts a message may have.
pub const MAX_PARTS: usize = 200;
/// Publishes a second per provider (a burst of this many, refilled at this rate).
pub const RATE: f64 = 50.0;

/// Platforms with chat in v1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Twitch,
    Youtube,
}

impl Platform {
    pub const ALL: [Platform; 2] = [Platform::Twitch, Platform::Youtube];

    pub fn as_str(self) -> &'static str {
        match self {
            Platform::Twitch => "twitch",
            Platform::Youtube => "youtube",
        }
    }

    /// The provider slot for this platform's chat: `chat.twitch`, `chat.youtube`.
    pub fn slot(self) -> &'static str {
        match self {
            Platform::Twitch => "chat.twitch",
            Platform::Youtube => "chat.youtube",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct User {
    pub id: String,
    pub display: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
    /// `#rrggbb`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// Known: `broadcaster`, `moderator`, `vip`, `subscriber`, `member`, `verified`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<String>,
}

/// One piece of a message, in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Part {
    Text {
        text: String,
    },
    /// An https image URL and the emote's code.
    Emote {
        url: String,
        alt: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Chat,
    System,
    Highlight,
}

/// One chat message, normalized across platforms (`chat-message.schema.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    /// The platform's message id; with `platform`, what `chat.delete` names.
    pub id: String,
    /// RFC 3339, as the platform says.
    pub at: String,
    pub platform: Platform,
    /// Whose chat: the login on Twitch, the channel id on YouTube.
    pub channel: String,
    pub user: User,
    pub parts: Vec<Part>,
    pub kind: Kind,
    /// The plugin that published it. Set by the engine; whatever was sent is replaced.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider: String,
}

/// `chat.delete-user`'s user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserRef {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
}

/// A `chat.*` event, as `{event, data}`: what clients hear, and what a provider sends as
/// `chat.publish`'s params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", content = "data")]
pub enum ChatEvent {
    #[serde(rename = "chat.message")]
    Message(ChatMessage),
    /// One message is gone.
    #[serde(rename = "chat.delete")]
    Delete { platform: Platform, id: String },
    /// Everything from one user is gone (a ban or a timeout).
    #[serde(rename = "chat.delete-user")]
    DeleteUser { platform: Platform, user: UserRef },
    /// One platform's chat, or every platform's when `platform` is absent.
    #[serde(rename = "chat.clear")]
    Clear {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        platform: Option<Platform>,
    },
}

impl ChatEvent {
    /// The event's name: `chat.message`, `chat.delete`, …
    pub fn name(&self) -> &'static str {
        match self {
            ChatEvent::Message(_) => "chat.message",
            ChatEvent::Delete { .. } => "chat.delete",
            ChatEvent::DeleteUser { .. } => "chat.delete-user",
            ChatEvent::Clear { .. } => "chat.clear",
        }
    }

    /// The event's `data`.
    pub fn data(&self) -> serde_json::Value {
        serde_json::to_value(self)
            .ok()
            .and_then(|mut v| v.get_mut("data").map(serde_json::Value::take))
            .unwrap_or_else(|| serde_json::json!({}))
    }

    /// The platform it's about; `None` for a clear of every platform.
    pub fn platform(&self) -> Option<Platform> {
        match self {
            ChatEvent::Message(m) => Some(m.platform),
            ChatEvent::Delete { platform, .. } | ChatEvent::DeleteUser { platform, .. } => {
                Some(*platform)
            }
            ChatEvent::Clear { platform } => *platform,
        }
    }
}

/// Why a well-formed publish wasn't taken: `accepted: false` with this `reason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    NotProvider,
    TooLong,
    RateLimit,
}

impl Refused {
    pub fn reason(self) -> &'static str {
        match self {
            Refused::NotProvider => "not-provider",
            Refused::TooLong => "too-long",
            Refused::RateLimit => "rate-limit",
        }
    }
}

/// What a publish did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Published {
    /// Taken. These are the events to send clients (a clear of every platform the caller
    /// provides goes out as one clear per platform).
    Accepted(Vec<ChatEvent>),
    Dropped(Refused),
}

fn bad(s: &str, max: usize) -> bool {
    s.is_empty() || s.len() > max
}

impl ChatMessage {
    /// Checks the shape the schema asks for. [`CheckError::TooLong`] for a message over the
    /// text or parts limit; [`CheckError::Invalid`] for anything else malformed, which the
    /// API answers with a 400.
    pub fn check(&self) -> Result<(), CheckError> {
        if self.parts.len() > MAX_PARTS {
            return Err(CheckError::TooLong);
        }
        let text: usize = self
            .parts
            .iter()
            .map(|p| match p {
                Part::Text { text } => text.len(),
                Part::Emote { .. } => 0,
            })
            .sum();
        if text > MAX_TEXT {
            return Err(CheckError::TooLong);
        }
        let invalid = |why: &str| Err(CheckError::Invalid(why.to_string()));
        if bad(&self.id, 200) {
            return invalid("`id` must be 1 to 200 characters");
        }
        if crate::stream_events::parse_rfc3339(&self.at).is_none() {
            return invalid("`at` must be an RFC 3339 time");
        }
        if bad(&self.channel, 100) {
            return invalid("`channel` must be 1 to 100 characters");
        }
        if bad(&self.user.id, 100) || bad(&self.user.display, 100) {
            return invalid("`user.id` and `user.display` must be 1 to 100 characters");
        }
        if self.user.login.as_ref().is_some_and(|l| l.len() > 100) {
            return invalid("`user.login` is over 100 characters");
        }
        if let Some(c) = &self.user.color {
            let hex = c.strip_prefix('#').unwrap_or("");
            if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return invalid("`user.color` must be #rrggbb");
            }
        }
        if self.user.roles.len() > 16
            || self.user.roles.iter().any(|r| {
                !r.starts_with(|c: char| c.is_ascii_lowercase())
                    || r.len() > 32
                    || !r
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            })
        {
            return invalid("`user.roles` must be at most 16 lowercase names");
        }
        if self.parts.is_empty() {
            return invalid("`parts` is empty");
        }
        for p in &self.parts {
            match p {
                Part::Text { text } if text.is_empty() => {
                    return invalid("a text part is empty");
                }
                Part::Emote { url, alt } => {
                    if !url.starts_with("https://") || url.len() > 500 {
                        return invalid("an emote's `url` must be https, at most 500 characters");
                    }
                    if bad(alt, 100) {
                        return invalid("an emote's `alt` must be 1 to 100 characters");
                    }
                }
                Part::Text { .. } => {}
            }
        }
        Ok(())
    }
}

/// What [`ChatMessage::check`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckError {
    /// Over the text or parts limit: a drop, not an error.
    TooLong,
    /// Malformed: a 400.
    Invalid(String),
}

/// A token bucket: [`RATE`] a second, bursts up to [`RATE`].
#[derive(Debug, Clone)]
struct Bucket {
    tokens: f64,
    at: Instant,
}

impl Bucket {
    fn take(&mut self, now: Instant) -> bool {
        let dt = now.saturating_duration_since(self.at).as_secs_f64();
        self.tokens = (self.tokens + dt * RATE).min(RATE);
        self.at = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// The chat stream: the ring and each provider's rate.
#[derive(Debug, Default)]
pub struct Chat {
    ring: VecDeque<ChatMessage>,
    rates: BTreeMap<String, Bucket>,
}

impl Chat {
    pub fn new() -> Self {
        Self::default()
    }

    /// Publishes `event` from plugin `provider`. `provides(platform)` says whether it's the
    /// selected chat provider for that platform. `Err` is a malformed event (a 400).
    pub fn publish(
        &mut self,
        provider: &str,
        provides: impl Fn(Platform) -> bool,
        event: ChatEvent,
        now: Instant,
    ) -> Result<Published, String> {
        // Which platforms this touches, and whether the caller provides them.
        let platforms: Vec<Platform> = match event.platform() {
            Some(p) if provides(p) => vec![p],
            Some(_) => vec![],
            None => Platform::ALL.into_iter().filter(|p| provides(*p)).collect(),
        };
        if platforms.is_empty() {
            return Ok(Published::Dropped(Refused::NotProvider));
        }
        match &event {
            ChatEvent::Message(m) => match m.check() {
                Ok(()) => {}
                Err(CheckError::TooLong) => return Ok(Published::Dropped(Refused::TooLong)),
                Err(CheckError::Invalid(why)) => return Err(why),
            },
            ChatEvent::Delete { id, .. } if bad(id, 200) => {
                return Err("`id` must be 1 to 200 characters".into());
            }
            ChatEvent::DeleteUser { user, .. } if bad(&user.id, 100) => {
                return Err("`user.id` must be 1 to 100 characters".into());
            }
            _ => {}
        }
        let bucket = self.rates.entry(provider.to_string()).or_insert(Bucket {
            tokens: RATE,
            at: now,
        });
        if !bucket.take(now) {
            return Ok(Published::Dropped(Refused::RateLimit));
        }
        let out = match event {
            ChatEvent::Message(mut m) => {
                m.provider = provider.to_string();
                if self.ring.len() == RING {
                    self.ring.pop_front();
                }
                self.ring.push_back(m.clone());
                vec![ChatEvent::Message(m)]
            }
            ChatEvent::Delete { platform, id } => {
                self.ring
                    .retain(|m| !(m.platform == platform && m.id == id));
                vec![ChatEvent::Delete { platform, id }]
            }
            ChatEvent::DeleteUser { platform, user } => {
                self.ring
                    .retain(|m| !(m.platform == platform && m.user.id == user.id));
                vec![ChatEvent::DeleteUser { platform, user }]
            }
            ChatEvent::Clear { .. } => {
                self.ring.retain(|m| !platforms.contains(&m.platform));
                if platforms.len() == Platform::ALL.len() {
                    vec![ChatEvent::Clear { platform: None }]
                } else {
                    platforms
                        .into_iter()
                        .map(|p| ChatEvent::Clear { platform: Some(p) })
                        .collect()
                }
            }
        };
        Ok(Published::Accepted(out))
    }

    /// The last `limit` messages (at most [`RING`]), oldest first.
    pub fn last(&self, limit: usize) -> Vec<ChatMessage> {
        let n = limit.min(self.ring.len());
        self.ring
            .iter()
            .skip(self.ring.len() - n)
            .cloned()
            .collect()
    }

    pub fn len(&self) -> usize {
        self.ring.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ring.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn msg(platform: Platform, id: &str, user: &str, text: &str) -> ChatMessage {
        ChatMessage {
            id: id.into(),
            at: "2026-12-07T20:15:42.120Z".into(),
            platform,
            channel: "iammrcupp".into(),
            user: User {
                id: user.into(),
                display: user.into(),
                login: None,
                color: Some("#1E90FF".into()),
                roles: vec!["vip".into()],
            },
            parts: vec![Part::Text { text: text.into() }],
            kind: Kind::Chat,
            provider: String::new(),
        }
    }

    fn both(_: Platform) -> bool {
        true
    }

    fn accepted(p: Result<Published, String>) -> Vec<ChatEvent> {
        match p {
            Ok(Published::Accepted(e)) => e,
            other => panic!("not accepted: {other:?}"),
        }
    }

    #[test]
    fn publish_then_read_and_the_engine_sets_the_provider() {
        let mut c = Chat::new();
        let now = Instant::now();
        let mut m = msg(Platform::Twitch, "a", "u1", "hi");
        m.provider = "someone-else".into();
        let out = accepted(c.publish("duplexchat", both, ChatEvent::Message(m), now));
        assert_eq!(out.len(), 1);
        let ChatEvent::Message(sent) = &out[0] else {
            panic!()
        };
        assert_eq!(sent.provider, "duplexchat");
        assert_eq!(c.last(50), vec![sent.clone()]);
        assert_eq!(out[0].name(), "chat.message");
        assert_eq!(out[0].data()["provider"], "duplexchat");
    }

    #[test]
    fn the_ring_keeps_the_last_200_oldest_first() {
        let mut c = Chat::new();
        let t0 = Instant::now();
        for i in 0..250 {
            // Well under the rate: one every 100 ms.
            let now = t0 + Duration::from_millis(100 * i);
            let m = msg(Platform::Youtube, &format!("m{i}"), "u", "x");
            accepted(c.publish("p", both, ChatEvent::Message(m), now));
        }
        assert_eq!(c.len(), RING);
        let all = c.last(1000);
        assert_eq!(all.first().unwrap().id, "m50");
        assert_eq!(all.last().unwrap().id, "m249");
        let three: Vec<_> = c.last(3).into_iter().map(|m| m.id).collect();
        assert_eq!(three, ["m247", "m248", "m249"]);
    }

    #[test]
    fn deletes_and_clears_edit_the_ring() {
        let mut c = Chat::new();
        let mut now = Instant::now();
        let mut put = |c: &mut Chat, m: ChatMessage| {
            now += Duration::from_millis(100);
            accepted(c.publish("p", both, ChatEvent::Message(m), now));
        };
        put(&mut c, msg(Platform::Twitch, "1", "alice", "a"));
        put(&mut c, msg(Platform::Twitch, "2", "bob", "b"));
        put(&mut c, msg(Platform::Youtube, "2", "carol", "c"));
        put(&mut c, msg(Platform::Twitch, "3", "bob", "d"));
        put(&mut c, msg(Platform::Youtube, "4", "dave", "e"));
        let ids = |c: &Chat| {
            c.last(RING)
                .into_iter()
                .map(|m| format!("{}:{}", m.platform.as_str(), m.id))
                .collect::<Vec<_>>()
        };

        let t = Instant::now() + Duration::from_secs(10);
        // A delete names platform + id: YouTube's "2" stays.
        accepted(c.publish(
            "p",
            both,
            ChatEvent::Delete {
                platform: Platform::Twitch,
                id: "2".into(),
            },
            t,
        ));
        assert_eq!(ids(&c), ["twitch:1", "youtube:2", "twitch:3", "youtube:4"]);

        accepted(c.publish(
            "p",
            both,
            ChatEvent::DeleteUser {
                platform: Platform::Twitch,
                user: UserRef {
                    id: "bob".into(),
                    login: None,
                },
            },
            t,
        ));
        assert_eq!(ids(&c), ["twitch:1", "youtube:2", "youtube:4"]);

        let out = accepted(c.publish(
            "p",
            both,
            ChatEvent::Clear {
                platform: Some(Platform::Youtube),
            },
            t,
        ));
        assert_eq!(
            out,
            [ChatEvent::Clear {
                platform: Some(Platform::Youtube)
            }]
        );
        assert_eq!(ids(&c), ["twitch:1"]);

        let out = accepted(c.publish("p", both, ChatEvent::Clear { platform: None }, t));
        assert_eq!(out, [ChatEvent::Clear { platform: None }]);
        assert!(c.is_empty());
    }

    #[test]
    fn a_non_provider_is_refused_and_a_bare_clear_only_clears_its_own_platforms() {
        let mut c = Chat::new();
        let now = Instant::now();
        let twitch_only = |p: Platform| p == Platform::Twitch;
        let yt = msg(Platform::Youtube, "y", "u", "hi");
        assert_eq!(
            c.publish("dx", twitch_only, ChatEvent::Message(yt.clone()), now),
            Ok(Published::Dropped(Refused::NotProvider))
        );
        assert!(c.is_empty());
        assert_eq!(
            c.publish("dx", |_| false, ChatEvent::Clear { platform: None }, now),
            Ok(Published::Dropped(Refused::NotProvider))
        );

        accepted(c.publish(
            "yt",
            |p| p == Platform::Youtube,
            ChatEvent::Message(yt),
            now,
        ));
        accepted(c.publish(
            "dx",
            twitch_only,
            ChatEvent::Message(msg(Platform::Twitch, "t", "u", "hi")),
            now,
        ));
        // dx provides only Twitch: its bare clear goes out as Twitch's, and YouTube's stays.
        let out = accepted(c.publish("dx", twitch_only, ChatEvent::Clear { platform: None }, now));
        assert_eq!(
            out,
            [ChatEvent::Clear {
                platform: Some(Platform::Twitch)
            }]
        );
        assert_eq!(c.last(10).len(), 1);
        assert_eq!(c.last(10)[0].platform, Platform::Youtube);
    }

    #[test]
    fn limits_text_parts_and_rate() {
        let mut c = Chat::new();
        let now = Instant::now();
        let mut long = msg(Platform::Twitch, "l", "u", &"x".repeat(MAX_TEXT));
        assert!(matches!(
            c.publish("p", both, ChatEvent::Message(long.clone()), now),
            Ok(Published::Accepted(_))
        ));
        long.parts.push(Part::Text { text: "y".into() });
        assert_eq!(
            c.publish("p", both, ChatEvent::Message(long), now),
            Ok(Published::Dropped(Refused::TooLong))
        );
        let mut many = msg(Platform::Twitch, "m", "u", "x");
        many.parts = vec![
            Part::Emote {
                url: "https://e.example/1.png".into(),
                alt: "Kappa".into(),
            };
            MAX_PARTS + 1
        ];
        assert_eq!(
            c.publish("p", both, ChatEvent::Message(many), now),
            Ok(Published::Dropped(Refused::TooLong))
        );

        // 50 a second per provider: the 51st in the same instant is dropped, another
        // provider has its own budget, and after a second there's room again.
        let mut c = Chat::new();
        let t = Instant::now();
        for i in 0..50 {
            let m = msg(Platform::Twitch, &format!("r{i}"), "u", "x");
            accepted(c.publish("p", both, ChatEvent::Message(m), t));
        }
        let m = msg(Platform::Twitch, "over", "u", "x");
        assert_eq!(
            c.publish("p", both, ChatEvent::Message(m.clone()), t),
            Ok(Published::Dropped(Refused::RateLimit))
        );
        accepted(c.publish("q", both, ChatEvent::Message(m.clone()), t));
        accepted(c.publish("p", both, ChatEvent::Message(m), t + Duration::from_secs(1)));
        assert_eq!(c.len(), 52);
    }

    #[test]
    fn malformed_messages_are_errors() {
        let mut c = Chat::new();
        let now = Instant::now();
        type Break = Box<dyn Fn(&mut ChatMessage)>;
        let cases: Vec<Break> = vec![
            Box::new(|m| m.id.clear()),
            Box::new(|m| m.at = "yesterday".into()),
            Box::new(|m| m.channel.clear()),
            Box::new(|m| m.user.display.clear()),
            Box::new(|m| m.user.color = Some("blue".into())),
            Box::new(|m| m.user.roles = vec!["Mod".into()]),
            Box::new(|m| m.parts.clear()),
            Box::new(|m| {
                m.parts = vec![Part::Text {
                    text: String::new(),
                }]
            }),
            Box::new(|m| {
                m.parts = vec![Part::Emote {
                    url: "http://e.example/1.png".into(),
                    alt: "K".into(),
                }]
            }),
        ];
        for (i, f) in cases.iter().enumerate() {
            let mut m = msg(Platform::Twitch, "x", "u", "hi");
            f(&mut m);
            assert!(
                c.publish("p", both, ChatEvent::Message(m), now).is_err(),
                "case {i}"
            );
        }
        assert!(c.is_empty());
    }

    #[test]
    fn events_round_trip_as_publish_params() {
        let v = serde_json::json!({
            "event": "chat.delete-user",
            "data": { "platform": "youtube", "user": { "id": "UCq3" } }
        });
        let e: ChatEvent = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(e.name(), "chat.delete-user");
        assert_eq!(serde_json::to_value(&e).unwrap(), v);
        let clear: ChatEvent =
            serde_json::from_value(serde_json::json!({ "event": "chat.clear", "data": {} }))
                .unwrap();
        assert_eq!(clear, ChatEvent::Clear { platform: None });
        assert_eq!(clear.data(), serde_json::json!({}));
    }
}
