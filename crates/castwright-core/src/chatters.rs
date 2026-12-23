// SPDX-License-Identifier: AGPL-3.0-or-later
//! Who chatted this stream (#688, #684): a count per chatter, kept per stream session, for the
//! recap's top chatters and for viewer points to pick up after a restart.
//!
//! No network code here, and **no message text, ever**. [`Chatters::record`] reads a message's
//! platform, user and kind, and nothing else: not its parts, not its id, not when the platform
//! says it was sent. What's kept per chatter is the platform, the platform's user id, the
//! latest display name and login, how many messages, when the first and last were (engine
//! time), and whether they're the broadcaster. System lines (a raid notice, a mode change)
//! aren't anyone talking and don't count.
//!
//! **On disk** it's one JSON file per stream, beside the recap: see [`crate::recap::Recaps`]
//! (`<session>.chatters.json`), written whole through a temporary file. The API writes it on a
//! timer while something changed and when the stream ends, never once per message, so a crash
//! loses at most the last few seconds of counts.
//!
//! ```json
//! {"version": 1, "session": 1765051200000, "chatters": [
//!   {"platform": "twitch", "user_id": "1234", "display": "Fen", "login": "fen",
//!    "messages": 42, "first_ms": 1765051260000, "last_ms": 1765054000000}
//! ]}
//! ```
//!
//! Everyone who chatted is counted, bots too; the recap's ignore list
//! ([`crate::recap::Rules::ignore_chatters`]) is applied when the top chatters are picked, so
//! changing it changes the next recap worked out, not what was counted.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::chat::{ChatMessage, Kind, Platform};

/// The file's format version.
pub const VERSION: u32 = 1;

/// Bots most channels run, left out of top chatters unless `[recap] ignore_chatters` says
/// otherwise. Matched, ignoring case, against the login, the display name and the user id.
pub const DEFAULT_IGNORE: &[&str] = &[
    "nightbot",
    "streamelements",
    "streamlabs",
    "moobot",
    "fossabot",
    "wizebot",
    "soundalerts",
    "sery_bot",
];

/// One chatter this stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chatter {
    pub platform: Platform,
    /// The platform's own id: a Twitch user id, a YouTube channel id.
    pub user_id: String,
    /// The latest display name seen.
    pub display: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
    pub messages: u64,
    /// When this engine counted their first message this stream, in ms since the Unix epoch.
    pub first_ms: u64,
    /// When it counted their latest.
    pub last_ms: u64,
    /// The channel's own account: never a top chatter, never paid watch points.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub broadcaster: bool,
}

impl Chatter {
    /// Whether `ignore` names this chatter: its login, display name (an `@` in front or not)
    /// or user id, ignoring case.
    pub fn ignored(&self, ignore: &[String]) -> bool {
        let names = [
            Some(self.display.trim_start_matches('@')),
            self.login.as_deref(),
            Some(self.user_id.as_str()),
        ];
        ignore.iter().any(|i| {
            let i = i.trim().trim_start_matches('@');
            !i.is_empty()
                && names
                    .iter()
                    .flatten()
                    .any(|n| !n.is_empty() && n.eq_ignore_ascii_case(i))
        })
    }
}

/// A top chatter, as the recap shows it: no user id, no times.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopChatter {
    pub platform: Platform,
    pub display: String,
    pub messages: u64,
}

/// What's on disk.
#[derive(Debug, Serialize, Deserialize)]
struct File {
    version: u32,
    session: u64,
    chatters: Vec<Chatter>,
}

/// One stream's chatters, and whether anything changed since they were last saved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chatters {
    session: u64,
    by_user: BTreeMap<(Platform, String), Chatter>,
    dirty: bool,
}

impl Chatters {
    /// None yet, for the stream `session`.
    pub fn new(session: u64) -> Self {
        Self {
            session,
            by_user: BTreeMap::new(),
            dirty: false,
        }
    }

    /// The stream session these are for.
    pub fn session(&self) -> u64 {
        self.session
    }

    /// Counts one message. Reads only who sent it and its kind; returns whether it counted (a
    /// system line or one with no user id doesn't).
    pub fn record(&mut self, m: &ChatMessage, now_ms: u64) -> bool {
        if m.kind == Kind::System || m.user.id.is_empty() {
            return false;
        }
        let broadcaster = m.user.roles.iter().any(|r| r == "broadcaster");
        let c = self
            .by_user
            .entry((m.platform, m.user.id.clone()))
            .or_insert_with(|| Chatter {
                platform: m.platform,
                user_id: m.user.id.clone(),
                display: String::new(),
                login: None,
                messages: 0,
                first_ms: now_ms,
                last_ms: now_ms,
                broadcaster: false,
            });
        if !m.user.display.is_empty() {
            c.display.clone_from(&m.user.display);
        }
        if m.user.login.is_some() {
            c.login.clone_from(&m.user.login);
        }
        c.messages += 1;
        c.last_ms = c.last_ms.max(now_ms);
        c.broadcaster |= broadcaster;
        self.dirty = true;
        true
    }

    /// Every chatter, by platform and user id.
    pub fn iter(&self) -> impl Iterator<Item = &Chatter> {
        self.by_user.values()
    }

    pub fn len(&self) -> usize {
        self.by_user.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_user.is_empty()
    }

    /// Changed since the last save.
    pub fn dirty(&self) -> bool {
        self.dirty
    }

    pub fn mark_saved(&mut self) {
        self.dirty = false;
    }

    /// The top `n`: most messages first; a tie goes to whoever started chatting first, then
    /// by platform and user id so the order never wobbles. The broadcaster and anyone `ignore`
    /// names are left out.
    pub fn top(&self, n: usize, ignore: &[String]) -> Vec<TopChatter> {
        let mut list: Vec<&Chatter> = self
            .by_user
            .values()
            .filter(|c| !c.broadcaster && c.messages > 0 && !c.ignored(ignore))
            .collect();
        list.sort_by(|a, b| {
            b.messages
                .cmp(&a.messages)
                .then(a.first_ms.cmp(&b.first_ms))
                .then(a.platform.cmp(&b.platform))
                .then(a.user_id.cmp(&b.user_id))
        });
        list.into_iter()
            .take(n)
            .map(|c| TopChatter {
                platform: c.platform,
                display: if c.display.is_empty() {
                    c.login.clone().unwrap_or_else(|| c.user_id.clone())
                } else {
                    c.display.clone()
                },
                messages: c.messages,
            })
            .collect()
    }

    /// The file's bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        serde_json::to_vec_pretty(&File {
            version: VERSION,
            session: self.session,
            chatters: self.by_user.values().cloned().collect(),
        })
        .expect("chatters always serialize")
    }

    /// From a file's bytes; `None` for one that isn't a chatters file this engine reads.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let f: File = serde_json::from_slice(bytes).ok()?;
        if f.version != VERSION {
            return None;
        }
        Some(Self {
            session: f.session,
            by_user: f
                .chatters
                .into_iter()
                .map(|c| ((c.platform, c.user_id.clone()), c))
                .collect(),
            dirty: false,
        })
    }
}

/// [`DEFAULT_IGNORE`] as owned strings.
pub fn default_ignore() -> Vec<String> {
    DEFAULT_IGNORE.iter().map(|s| (*s).to_owned()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{Part, User};

    fn msg(platform: Platform, id: &str, display: &str, text: &str) -> ChatMessage {
        ChatMessage {
            id: format!("m-{id}-{text}"),
            at: "2026-12-20T20:00:00Z".into(),
            platform,
            channel: "c".into(),
            user: User {
                id: id.into(),
                display: display.into(),
                login: Some(display.to_lowercase()),
                color: None,
                roles: Vec::new(),
            },
            parts: vec![Part::Text { text: text.into() }],
            kind: Kind::Chat,
            provider: "duplexchat".into(),
        }
    }

    #[test]
    fn counts_per_platform_and_user_with_the_latest_name() {
        let mut c = Chatters::new(1);
        assert!(c.record(&msg(Platform::Twitch, "1", "Fen", "hi"), 10));
        assert!(c.record(&msg(Platform::Twitch, "1", "FenRenamed", "again"), 20));
        // Same id on the other platform is someone else.
        assert!(c.record(&msg(Platform::Youtube, "1", "Yuki", "yo"), 30));
        let mut sys = msg(Platform::Twitch, "2", "Raider", "raid incoming");
        sys.kind = Kind::System;
        assert!(!c.record(&sys, 40));
        assert!(!c.record(&msg(Platform::Twitch, "", "Nobody", "x"), 40));
        assert_eq!(c.len(), 2);
        let fen = c.iter().find(|x| x.platform == Platform::Twitch).unwrap();
        assert_eq!(
            (
                fen.messages,
                fen.display.as_str(),
                fen.first_ms,
                fen.last_ms
            ),
            (2, "FenRenamed", 10, 20)
        );
        assert!(c.dirty());
    }

    #[test]
    fn top_orders_by_messages_then_who_chatted_first() {
        let mut c = Chatters::new(1);
        // Bo: 3, Al and Cy: 2 each (Cy first), Di: 1.
        for (id, name, at) in [
            ("a", "Al", 20),
            ("c", "Cy", 10),
            ("b", "Bo", 30),
            ("b", "Bo", 31),
            ("a", "Al", 40),
            ("c", "Cy", 41),
            ("b", "Bo", 50),
            ("d", "Di", 5),
        ] {
            c.record(&msg(Platform::Twitch, id, name, "x"), at);
        }
        let top: Vec<(String, u64)> = c
            .top(3, &[])
            .into_iter()
            .map(|t| (t.display, t.messages))
            .collect();
        assert_eq!(top, [("Bo".into(), 3), ("Cy".into(), 2), ("Al".into(), 2)]);
        assert_eq!(c.top(10, &[]).len(), 4);
        assert!(c.top(0, &[]).is_empty());
    }

    #[test]
    fn the_broadcaster_and_ignored_names_are_never_top() {
        let mut c = Chatters::new(1);
        let mut me = msg(Platform::Twitch, "0", "YOLOrepair", "welcome");
        me.user.roles = vec!["broadcaster".into()];
        for _ in 0..5 {
            c.record(&me, 1);
            c.record(&msg(Platform::Twitch, "9", "Nightbot", "!discord"), 1);
        }
        c.record(&msg(Platform::Youtube, "UCbot", "My Relay", "x"), 1);
        c.record(&msg(Platform::Twitch, "1", "Fen", "x"), 2);
        let ignore = vec!["NIGHTBOT".into(), "@ucbot".into()];
        let top = c.top(10, &ignore);
        assert_eq!(top.len(), 1);
        assert_eq!(top[0].display, "Fen");
        // With nothing ignored the bot shows; the broadcaster never does.
        assert_eq!(c.top(10, &[]).len(), 3);
    }

    #[test]
    fn the_file_round_trips_and_never_holds_text() {
        let mut c = Chatters::new(1765051200000);
        c.record(
            &msg(
                Platform::Twitch,
                "1",
                "Fen",
                "my secret password is hunter2",
            ),
            5,
        );
        let bytes = c.to_bytes();
        let s = String::from_utf8(bytes.clone()).unwrap();
        assert!(!s.contains("hunter2"), "{s}");
        assert!(!s.contains("m-1-"), "message ids aren't kept: {s}");
        let back = Chatters::from_bytes(&bytes).unwrap();
        assert_eq!(back.session(), 1765051200000);
        assert_eq!(
            back.iter().collect::<Vec<_>>(),
            c.iter().collect::<Vec<_>>()
        );
        assert!(!back.dirty());
        assert!(Chatters::from_bytes(b"{\"version\":2,\"session\":1,\"chatters\":[]}").is_none());
    }
}
