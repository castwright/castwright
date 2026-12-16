// SPDX-License-Identifier: AGPL-3.0-or-later
//! End-of-stream credits (#226): who supported this stream, grouped by kind, names only.
//!
//! Credits are worked out from a [`Session`]'s events, the same events the store replays
//! from disk on start, so an engine restart mid-stream (or after it) keeps them. Nothing
//! here is stored on its own.
//!
//! The rules:
//! - **Groups**, in roll order: [`Group::Gifts`] (gifted Twitch subs and YouTube
//!   memberships), [`Group::Subs`] (Twitch subs and resubs, YouTube members and milestones),
//!   [`Group::Cheers`] (bits), [`Group::SuperChats`] (Super Chats and Super Stickers),
//!   [`Group::Tips`] (donations and charity) and [`Group::Raids`]. Follows, redemptions and
//!   hype trains aren't credited.
//! - **One name per person per group**, in the order they first showed up. People are the
//!   same person when the leaderboard would say so (id, else login, else name, per
//!   platform). The latest display name wins: people rename.
//! - **Anonymous** shows once per group and platform, however many anonymous events there
//!   were.
//! - **Never credited:** test events, hidden events (a moderator's removal, #259) and gifted
//!   subs or memberships (the recipient didn't pay; the gifter is credited under gifts).
//! - **Names only**: no amounts, no messages.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::stream_events::{ANONYMOUS, Kind, Platform, Session, StreamEvent};

/// A credits group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Group {
    Gifts,
    Subs,
    Cheers,
    SuperChats,
    Tips,
    Raids,
}

impl Group {
    /// Every group, in roll order.
    pub const ALL: [Group; 6] = [
        Group::Gifts,
        Group::Subs,
        Group::Cheers,
        Group::SuperChats,
        Group::Tips,
        Group::Raids,
    ];

    /// The name used in URLs and on the wire (`?kinds=gifts,raids`).
    pub fn name(self) -> &'static str {
        match self {
            Group::Gifts => "gifts",
            Group::Subs => "subs",
            Group::Cheers => "cheers",
            Group::SuperChats => "super_chats",
            Group::Tips => "tips",
            Group::Raids => "raids",
        }
    }

    /// The heading a page shows over the group.
    pub fn heading(self) -> &'static str {
        match self {
            Group::Gifts => "Gifted subs & memberships",
            Group::Subs => "Subs & members",
            Group::Cheers => "Cheers",
            Group::SuperChats => "Super Chats",
            Group::Tips => "Tips",
            Group::Raids => "Raiders",
        }
    }

    /// The group an event is credited under, if any.
    pub fn of(kind: Kind) -> Option<Group> {
        Some(match kind {
            Kind::Gift | Kind::MemberGift => Group::Gifts,
            Kind::Sub | Kind::Resub | Kind::Member | Kind::MemberMilestone => Group::Subs,
            Kind::Cheer => Group::Cheers,
            Kind::SuperChat | Kind::SuperSticker => Group::SuperChats,
            Kind::Donation | Kind::Charity => Group::Tips,
            Kind::Raid => Group::Raids,
            Kind::Follow | Kind::Redemption | Kind::HypeTrain | Kind::Purchase => return None,
        })
    }
}

/// One name in the credits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Name {
    pub platform: Platform,
    pub display: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub anonymous: bool,
}

/// One group's names, in the order they first showed up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreditGroup {
    pub group: Group,
    pub heading: String,
    pub names: Vec<Name>,
}

/// A stream's credits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Credits {
    /// The session they're from.
    pub session: u64,
    /// Whether that session is still open (false: the stream ended and these are its last).
    pub live: bool,
    /// Only the groups with names, in roll order.
    pub groups: Vec<CreditGroup>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Who {
    Named(Platform, String),
    Anonymous(Platform),
}

impl Credits {
    /// The credits for `session`.
    pub fn of(session: &Session) -> Credits {
        let mut names: HashMap<Group, Vec<Name>> = HashMap::new();
        let mut index: HashMap<(Group, Who), usize> = HashMap::new();
        for e in session.events.iter().filter(|e| credited(e)) {
            let Some(group) = Group::of(e.kind) else {
                continue;
            };
            let who = match e.user.key() {
                Some(k) => Who::Named(e.platform, k),
                None => Who::Anonymous(e.platform),
            };
            let anonymous = matches!(who, Who::Anonymous(_));
            let display = if anonymous {
                ANONYMOUS.to_owned()
            } else {
                e.user.shown().to_owned()
            };
            let list = names.entry(group).or_default();
            match index.get(&(group, who.clone())) {
                Some(&i) => list[i].display = display,
                None => {
                    index.insert((group, who), list.len());
                    list.push(Name {
                        platform: e.platform,
                        display,
                        anonymous,
                    });
                }
            }
        }
        let groups = Group::ALL
            .iter()
            .filter_map(|&g| {
                let names = names.remove(&g)?;
                Some(CreditGroup {
                    group: g,
                    heading: g.heading().to_owned(),
                    names,
                })
            })
            .collect();
        Credits {
            session: session.id,
            live: !session.is_closed(),
            groups,
        }
    }

    /// Whether there's no one to thank.
    pub fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }
}

/// Whether an event earns a name in the credits (see the module's rules).
fn credited(e: &StreamEvent) -> bool {
    !e.test && !e.hidden && !e.gifted && !e.refund
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream_events::{Amount, Removal, Store, User};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let d = std::env::temp_dir().join(format!(
                "cw-credits-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&d);
            Self(d)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn user(name: &str) -> User {
        User {
            id: Some(format!("id-{}", name.to_lowercase())),
            login: Some(name.to_lowercase()),
            display: name.to_owned(),
            anonymous: false,
        }
    }

    fn anon() -> User {
        User {
            anonymous: true,
            ..User::default()
        }
    }

    fn ev(platform: Platform, kind: Kind, pid: &str, user: User) -> StreamEvent {
        let amount = match kind {
            Kind::Gift | Kind::MemberGift => Some(Amount::Subs {
                count: 5,
                tier: None,
            }),
            Kind::Cheer => Some(Amount::Bits { bits: 100 }),
            Kind::SuperChat | Kind::Donation => Some(Amount::Money {
                micros: 5_000_000,
                currency: "USD".into(),
            }),
            Kind::Raid => Some(Amount::Viewers { viewers: 30 }),
            _ => None,
        };
        StreamEvent {
            id: 0,
            platform_id: Some(pid.to_owned()),
            at: "2026-12-07T20:00:00Z".to_owned(),
            platform,
            kind,
            user,
            amount,
            usd_cents: None,
            message: Some("hello chat".into()),
            gifter_total: None,
            gifted: false,
            gift_platform_id: None,
            gift_of: None,
            test: false,
            ack: false,
            hidden: false,
            message_removed: false,
            refund: false,
        }
    }

    fn names(c: &Credits, g: Group) -> Vec<String> {
        c.groups
            .iter()
            .find(|x| x.group == g)
            .map(|x| x.names.iter().map(|n| n.display.clone()).collect())
            .unwrap_or_default()
    }

    /// A small stream on both platforms.
    fn record_stream(s: &mut Store) {
        use Kind::*;
        use Platform::*;
        let events = [
            ev(Twitch, Follow, "t0", user("Lurker")),
            ev(Twitch, Gift, "t1", user("Pat")),
            ev(Youtube, MemberGift, "y1", user("Sam")),
            ev(Twitch, Sub, "t2", user("Ana")),
            ev(Twitch, Resub, "t3", user("Bo")),
            ev(Youtube, Member, "y2", user("Cy")),
            ev(Youtube, MemberMilestone, "y3", user("Di")),
            ev(Twitch, Cheer, "t4", user("Ed")),
            ev(Twitch, Cheer, "t5", user("Fay")),
            ev(Youtube, SuperChat, "y4", user("Gus")),
            ev(Youtube, SuperSticker, "y5", user("Hal")),
            ev(External, Donation, "x1", user("Ivy")),
            ev(Twitch, Raid, "t6", user("Jo")),
            ev(Twitch, Redemption, "t7", user("Kit")),
        ];
        for e in events {
            s.record(e).unwrap();
        }
    }

    #[test]
    fn groups_come_in_roll_order_with_both_platforms_and_names_only() {
        let d = TempDir::new();
        let mut s = Store::open(&d.0).unwrap();
        s.open_session(1_000).unwrap();
        record_stream(&mut s);
        let c = s.credits().unwrap();
        assert!(c.live);
        assert_eq!(
            c.groups.iter().map(|g| g.group).collect::<Vec<_>>(),
            Group::ALL.to_vec()
        );
        assert_eq!(names(&c, Group::Gifts), ["Pat", "Sam"]);
        assert_eq!(names(&c, Group::Subs), ["Ana", "Bo", "Cy", "Di"]);
        assert_eq!(names(&c, Group::Cheers), ["Ed", "Fay"]);
        assert_eq!(names(&c, Group::SuperChats), ["Gus", "Hal"]);
        assert_eq!(names(&c, Group::Tips), ["Ivy"]);
        assert_eq!(names(&c, Group::Raids), ["Jo"]);
        let json = serde_json::to_string(&c).unwrap();
        for leak in [
            "Lurker",
            "Kit",
            "hello chat",
            "message",
            "micros",
            "bits",
            "viewers",
        ] {
            assert!(!json.contains(leak), "{leak} in {json}");
        }
    }

    #[test]
    fn a_person_shows_once_per_group_with_their_latest_name() {
        let d = TempDir::new();
        let mut s = Store::open(&d.0).unwrap();
        s.open_session(1_000).unwrap();
        use Kind::*;
        use Platform::*;
        s.record(ev(Twitch, Cheer, "a", user("Ed"))).unwrap();
        s.record(ev(Twitch, Cheer, "b", user("Fay"))).unwrap();
        // Ed renames between cheers: same id, so same person.
        let renamed = User {
            display: "EdTheGreat".into(),
            ..user("Ed")
        };
        s.record(ev(Twitch, Cheer, "c", renamed)).unwrap();
        // A redelivery isn't a second event at all.
        s.record(ev(Twitch, Cheer, "b", user("Fay"))).unwrap();
        // The same name on the other platform is someone else.
        s.record(ev(Youtube, SuperChat, "d", user("Ed"))).unwrap();
        s.record(ev(Youtube, SuperSticker, "e", user("Ed")))
            .unwrap();
        // Ed also gifted, under his old name: one name per group, each group's own latest.
        s.record(ev(Twitch, Gift, "f", user("Ed"))).unwrap();
        // Anonymous: once per group and platform.
        s.record(ev(Twitch, Gift, "g", anon())).unwrap();
        s.record(ev(Twitch, Gift, "h", anon())).unwrap();
        s.record(ev(Youtube, MemberGift, "i", anon())).unwrap();

        let c = s.credits().unwrap();
        assert_eq!(names(&c, Group::Cheers), ["EdTheGreat", "Fay"]);
        assert_eq!(names(&c, Group::SuperChats), ["Ed"]);
        assert_eq!(names(&c, Group::Gifts), ["Ed", "Anonymous", "Anonymous"]);
        let gifts = &c.groups.iter().find(|g| g.group == Group::Gifts).unwrap();
        assert!(gifts.names[1].anonymous && gifts.names[1].platform == Twitch);
        assert!(gifts.names[2].anonymous && gifts.names[2].platform == Youtube);
    }

    #[test]
    fn tests_removals_and_gift_recipients_are_never_credited() {
        let d = TempDir::new();
        let mut s = Store::open(&d.0).unwrap();
        s.open_session(1_000).unwrap();
        use Kind::*;
        use Platform::*;
        s.record(StreamEvent {
            test: true,
            ..ev(Twitch, Cheer, "a", user("Tester"))
        })
        .unwrap();
        s.record(ev(Twitch, Cheer, "b", user("Troll"))).unwrap();
        s.record(ev(Twitch, Gift, "c", user("Pat"))).unwrap();
        s.record(StreamEvent {
            gifted: true,
            ..ev(Twitch, Sub, "d", user("Lucky"))
        })
        .unwrap();
        s.remove(&Removal {
            platform: Twitch,
            user: user("Troll"),
            message_id: None,
            event_id: None,
        })
        .unwrap();
        let c = s.credits().unwrap();
        assert_eq!(names(&c, Group::Gifts), ["Pat"]);
        assert!(names(&c, Group::Cheers).is_empty());
        assert!(names(&c, Group::Subs).is_empty(), "{c:?}");
        assert_eq!(c.groups.len(), 1, "empty groups are left out");
    }

    #[test]
    fn credits_survive_a_restart_mid_stream_and_after_the_end() {
        let d = TempDir::new();
        let before = {
            let mut s = Store::open(&d.0).unwrap();
            s.open_session(1_000).unwrap();
            record_stream(&mut s);
            s.remove(&Removal {
                platform: Platform::Twitch,
                user: user("Fay"),
                message_id: None,
                event_id: None,
            })
            .unwrap();
            s.credits().unwrap()
        };
        assert!(!names(&before, Group::Cheers).contains(&"Fay".to_owned()));

        // The engine stops mid-stream and comes back: the same session, the same credits.
        let mut s = Store::open(&d.0).unwrap();
        assert_eq!(s.credits().unwrap(), before);

        // The stream ends: the credits stay, marked as the last stream's.
        s.close_session(2_000).unwrap();
        let ended = s.credits().unwrap();
        assert!(!ended.live);
        assert_eq!(ended.groups, before.groups);
        drop(s);

        // And after another restart off air.
        let mut s = Store::open(&d.0).unwrap();
        assert_eq!(s.credits().unwrap(), ended);

        // The next stream starts empty.
        s.open_session(3_000).unwrap();
        let next = s.credits().unwrap();
        assert!(next.live && next.is_empty());
    }

    #[test]
    fn no_stream_yet_means_no_credits() {
        let d = TempDir::new();
        assert!(Store::open(&d.0).unwrap().credits().is_none());
    }
}
