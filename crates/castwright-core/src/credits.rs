// SPDX-License-Identifier: AGPL-3.0-or-later
//! End-of-stream credits (#226): who supported this stream, grouped by kind, names only.
//!
//! Credits are worked out from a [`Session`]'s events, the same events the store replays
//! from disk on start, so an engine restart mid-stream (or after it) keeps them. Nothing
//! here is stored on its own.
//!
//! The rules:
//! - **Groups**, in roll order: [`Group::Patrons`] (every active Patreon patron, one heading
//!   per tier, dearest first: the [`Roster`] the engine fetches, #689, plus pledges made during
//!   the stream), [`Group::Gifts`] (gifted Twitch subs and YouTube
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
//! - **Patrons** come from the roster, which isn't a session's: it's merged in when the credits
//!   are read ([`Credits::with_roster`]). A pledge made during the stream (#434) goes under its
//!   tier even before the next roster fetch, and never under subs. A patron who hid their name
//!   isn't shown.
//! - **Logos** (`[credits] logos`): pictures the credits page shows at the end, under "Made
//!   with", each a local file the engine serves to the page. They're the streamer's own (a
//!   channel's mark, a shop's, a label's), so they live in the config, not in the engine.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::stream_events::{ANONYMOUS, Kind, Platform, Session, StreamEvent};

/// The most `[credits] logos` there may be.
pub const MAX_LOGOS: usize = 16;

/// The picture files a logo may be.
pub const LOGO_TYPES: &[&str] = &["svg", "png", "jpg", "jpeg", "webp"];

/// `[credits]` in the config.
///
/// ```toml
/// [credits]
/// logos = [
///   { name = "YOLO Electronics Repair", file = "/home/me/logos/yolo.svg" },
///   { name = "Audiophore", file = "/home/me/logos/audiophore.png" },
/// ]
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreditsConfig {
    /// Shown at the end of the roll, in this order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub logos: Vec<CreditLogo>,
}

/// One `[credits] logos` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreditLogo {
    /// Who or what it is: the picture's alt text.
    pub name: String,
    /// The picture: SVG, PNG, JPEG or WebP.
    pub file: PathBuf,
}

impl CreditsConfig {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// What's wrong with it, each said in full. Whether the files are there is checked when
    /// they're asked for: a missing logo shouldn't stop the engine.
    pub fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.logos.len() > MAX_LOGOS {
            out.push(format!(
                "credits.logos: {} logos, at most {MAX_LOGOS}",
                self.logos.len()
            ));
        }
        for (i, l) in self.logos.iter().enumerate() {
            let name = l.name.trim();
            if name.is_empty() {
                out.push(format!("credits.logos[{i}]: needs a name"));
            } else if name.chars().count() > 60 {
                out.push(format!(
                    "credits.logos[{i}]: the name is over 60 characters"
                ));
            }
            if logo_type(&l.file).is_none() {
                out.push(format!(
                    "credits.logos[{i}]: `{}` isn't one of {}",
                    l.file.display(),
                    LOGO_TYPES.join(", ")
                ));
            }
        }
        out
    }
}

/// A logo file's type, from its extension, if it's one the page can show.
pub fn logo_type(file: &std::path::Path) -> Option<&'static str> {
    let ext = file.extension()?.to_str()?.to_ascii_lowercase();
    LOGO_TYPES.iter().copied().find(|t| *t == ext)
}

/// A credits group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Group {
    Patrons,
    Gifts,
    Subs,
    Cheers,
    SuperChats,
    Tips,
    Raids,
}

impl Group {
    /// Every group, in roll order.
    pub const ALL: [Group; 7] = [
        Group::Patrons,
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
            Group::Patrons => "patrons",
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
            Group::Patrons => "Patrons",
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
    /// For [`Group::Patrons`], the Patreon tier's title: patrons come one group per tier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    pub heading: String,
    pub names: Vec<Name>,
}

/// One Patreon tier's active patrons, as the engine last fetched them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RosterTier {
    /// The tier's title; `None` for patrons pledging without a tier.
    pub title: Option<String>,
    /// The tier's price, for the order (dearest first).
    pub amount_cents: u64,
    pub names: Vec<String>,
}

/// Every active Patreon patron by tier (#689). Kept in memory only.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Roster {
    pub tiers: Vec<RosterTier>,
}

impl Roster {
    /// A roster from `(name, tier title, tier cents)` per patron: names trimmed, empty ones
    /// left out, one name per tier (ignoring case), tiers dearest first (no tier last), names
    /// in alphabetical order so the roll doesn't reshuffle between fetches.
    pub fn from_patrons(
        patrons: impl IntoIterator<Item = (String, Option<String>, u64)>,
    ) -> Roster {
        let mut tiers: Vec<RosterTier> = Vec::new();
        for (name, title, cents) in patrons {
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            let title = title.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty());
            let i = match tiers.iter().position(|t| t.title == title) {
                Some(i) => i,
                None => {
                    tiers.push(RosterTier {
                        title,
                        amount_cents: cents,
                        names: Vec::new(),
                    });
                    tiers.len() - 1
                }
            };
            let t = &mut tiers[i];
            t.amount_cents = t.amount_cents.max(cents);
            if !t.names.iter().any(|n| same_name(n, name)) {
                t.names.push(name.to_owned());
            }
        }
        for t in &mut tiers {
            t.names.sort_by_key(|n| n.to_lowercase());
        }
        tiers.sort_by(|a, b| {
            (a.title.is_none(), std::cmp::Reverse(a.amount_cents))
                .cmp(&(b.title.is_none(), std::cmp::Reverse(b.amount_cents)))
        });
        Roster { tiers }
    }

    /// How many patrons, over every tier.
    pub fn patrons(&self) -> usize {
        self.tiers.iter().map(|t| t.names.len()).sum()
    }
}

/// The heading over one tier's patrons.
fn tier_heading(title: Option<&str>) -> String {
    match title {
        Some(t) => format!("Patreon — {t}"),
        None => Group::Patrons.heading().to_owned(),
    }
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
        // Pledges made during the stream, by tier, in the order they came.
        let mut pledges: Vec<CreditGroup> = Vec::new();
        for e in session.events.iter().filter(|e| credited(e)) {
            if let Some(tier) = patreon_pledge(e) {
                if e.user.anonymous {
                    continue;
                }
                let shown = e.user.shown().trim();
                if shown.is_empty() {
                    continue;
                }
                let i = match pledges.iter().position(|g| g.tier == tier) {
                    Some(i) => i,
                    None => {
                        pledges.push(CreditGroup {
                            group: Group::Patrons,
                            heading: tier_heading(tier.as_deref()),
                            tier,
                            names: Vec::new(),
                        });
                        pledges.len() - 1
                    }
                };
                add_name(&mut pledges[i].names, shown);
                continue;
            }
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
        let groups = pledges
            .into_iter()
            .chain(Group::ALL.iter().filter_map(|&g| {
                let names = names.remove(&g)?;
                Some(CreditGroup {
                    group: g,
                    tier: None,
                    heading: g.heading().to_owned(),
                    names,
                })
            }))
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

    /// These credits with every patron on `roster` in: the roster's tiers first (dearest
    /// first), each with the pledges made during the stream in that tier added after the
    /// roster's names, then any tier only the stream's pledges have. A name already on the
    /// roster isn't shown twice, whichever tier it's under there.
    pub fn with_roster(mut self, roster: Option<&Roster>) -> Credits {
        let Some(roster) = roster else {
            return self;
        };
        let (pledges, rest): (Vec<CreditGroup>, Vec<CreditGroup>) = self
            .groups
            .into_iter()
            .partition(|g| g.group == Group::Patrons);
        let on_roster = |n: &str| {
            roster
                .tiers
                .iter()
                .any(|t| t.names.iter().any(|r| same_name(r, n)))
        };
        let mut patrons: Vec<CreditGroup> = roster
            .tiers
            .iter()
            .map(|t| CreditGroup {
                group: Group::Patrons,
                tier: t.title.clone(),
                heading: tier_heading(t.title.as_deref()),
                names: t
                    .names
                    .iter()
                    .map(|n| Name {
                        platform: Platform::External,
                        display: n.clone(),
                        anonymous: false,
                    })
                    .collect(),
            })
            .collect();
        for p in pledges {
            let new: Vec<Name> = p
                .names
                .into_iter()
                .filter(|n| !on_roster(&n.display))
                .collect();
            if new.is_empty() {
                continue;
            }
            match patrons.iter_mut().find(|g| g.tier == p.tier) {
                Some(g) => g.names.extend(new),
                None => patrons.push(CreditGroup { names: new, ..p }),
            }
        }
        patrons.retain(|g| !g.names.is_empty());
        self.groups = patrons.into_iter().chain(rest).collect();
        self
    }
}

/// Two patron names are one person when they match ignoring case.
fn same_name(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

/// Adds a patron's name to a tier's list unless it's there.
fn add_name(list: &mut Vec<Name>, display: &str) {
    if !list.iter().any(|n| same_name(&n.display, display)) {
        list.push(Name {
            platform: Platform::External,
            display: display.to_owned(),
            anonymous: false,
        });
    }
}

/// A new Patreon pledge from the relay (#434): its tier's title (`None` without one).
fn patreon_pledge(e: &StreamEvent) -> Option<Option<String>> {
    let pledge = e.platform == Platform::External
        && e.kind == Kind::Member
        && e.platform_id
            .as_deref()
            .is_some_and(|p| p.starts_with("patreon:"));
    if !pledge {
        return None;
    }
    Some(match &e.amount {
        Some(crate::stream_events::Amount::Subs { tier, .. }) => {
            tier.clone().filter(|t| !t.trim().is_empty())
        }
        _ => None,
    })
}

/// Whether an event earns a name in the credits (see the module's rules).
fn credited(e: &StreamEvent) -> bool {
    !e.test && !e.hidden && !e.gifted && !e.refund
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream_events::{Amount, Removal, Store, User};

    #[test]
    fn logos_read_from_the_config_and_bad_ones_say_why() {
        let c: CreditsConfig = toml::from_str(
            r#"logos = [
                { name = "YOLO", file = "/l/yolo.svg" },
                { name = "Audiophore", file = "/l/a.PNG" },
            ]"#,
        )
        .unwrap();
        assert_eq!(c.logos.len(), 2);
        assert!(c.problems().is_empty(), "{:?}", c.problems());
        assert_eq!(logo_type(&c.logos[1].file), Some("png"));

        let bad = CreditsConfig {
            logos: vec![
                CreditLogo {
                    name: " ".into(),
                    file: "/l/x.gif".into(),
                },
                CreditLogo {
                    name: "x".repeat(61),
                    file: "/l/noext".into(),
                },
            ],
        };
        let p = bad.problems();
        assert_eq!(p.len(), 4, "{p:?}");
        assert!(
            p[0].contains("needs a name") && p[1].contains("x.gif"),
            "{p:?}"
        );

        let many = CreditsConfig {
            logos: (0..=MAX_LOGOS)
                .map(|i| CreditLogo {
                    name: format!("{i}"),
                    file: "/l/a.svg".into(),
                })
                .collect(),
        };
        assert!(many.problems()[0].contains("at most"));
        assert!(toml::from_str::<CreditsConfig>("logo = []").is_err());
    }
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
            reward: None,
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
            Group::ALL[1..].to_vec(),
            "no patrons without a roster or a pledge"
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

    fn pledge(pid: &str, name: &str, tier: Option<&str>) -> StreamEvent {
        StreamEvent {
            amount: Some(Amount::Subs {
                count: 1,
                tier: tier.map(str::to_owned),
            }),
            ..ev(
                Platform::External,
                Kind::Member,
                &format!("patreon:create:{pid}"),
                user(name),
            )
        }
    }

    fn roster() -> Roster {
        Roster::from_patrons([
            ("zed".to_owned(), Some("Bench Buddy".to_owned()), 500),
            ("Amy".to_owned(), Some("Solder Sponsor".to_owned()), 2500),
            ("  ".to_owned(), Some("Bench Buddy".to_owned()), 500),
            ("Bea".to_owned(), Some("Bench Buddy".to_owned()), 500),
            ("bea".to_owned(), Some("Bench Buddy".to_owned()), 500),
            ("Cal".to_owned(), None, 300),
        ])
    }

    fn patron_tiers(c: &Credits) -> Vec<(Option<String>, String, Vec<String>)> {
        c.groups
            .iter()
            .filter(|g| g.group == Group::Patrons)
            .map(|g| {
                (
                    g.tier.clone(),
                    g.heading.clone(),
                    g.names.iter().map(|n| n.display.clone()).collect(),
                )
            })
            .collect()
    }

    #[test]
    fn a_roster_is_dearest_tier_first_alphabetical_and_without_blanks_or_repeats() {
        let r = roster();
        let titles: Vec<_> = r.tiers.iter().map(|t| t.title.as_deref()).collect();
        assert_eq!(titles, [Some("Solder Sponsor"), Some("Bench Buddy"), None]);
        assert_eq!(r.tiers[1].names, ["Bea", "zed"]);
        assert_eq!(r.patrons(), 4);
    }

    #[test]
    fn patrons_roll_first_by_tier_and_new_pledges_leave_the_subs() {
        let d = TempDir::new();
        let mut s = Store::open(&d.0).unwrap();
        s.open_session(1_000).unwrap();
        record_stream(&mut s);
        // During the stream: one new patron in a roster tier, one already on the roster,
        // one in a tier nobody else is in, and a Ko-fi membership that stays a member.
        s.record(pledge("1", "Dot", Some("Bench Buddy"))).unwrap();
        s.record(pledge("2", "AMY", Some("Solder Sponsor")))
            .unwrap();
        s.record(pledge("3", "Eli", Some("Scope Saver"))).unwrap();
        s.record(ev(Platform::External, Kind::Member, "kofi:9", user("Kofi")))
            .unwrap();

        // Before the first roster fetch, the pledges alone, by tier.
        let c = s.credits().unwrap();
        assert_eq!(c.groups[0].group, Group::Patrons);
        let tiers: Vec<_> = patron_tiers(&c).into_iter().map(|(_, _, n)| n).collect();
        assert_eq!(tiers, [vec!["Dot"], vec!["AMY"], vec!["Eli"]]);
        assert_eq!(names(&c, Group::Subs), ["Ana", "Bo", "Cy", "Di", "Kofi"]);

        // With the roster: its tiers first, new names added, nobody twice.
        assert!(s.set_patrons(Some(roster())));
        assert!(
            !s.set_patrons(Some(roster())),
            "the same roster isn't a change"
        );
        let c = s.credits().unwrap();
        assert_eq!(
            patron_tiers(&c),
            [
                (
                    Some("Solder Sponsor".into()),
                    "Patreon — Solder Sponsor".into(),
                    vec!["Amy".into()]
                ),
                (
                    Some("Bench Buddy".into()),
                    "Patreon — Bench Buddy".into(),
                    vec!["Bea".into(), "zed".into(), "Dot".into()]
                ),
                (None, "Patrons".into(), vec!["Cal".into()]),
                (
                    Some("Scope Saver".into()),
                    "Patreon — Scope Saver".into(),
                    vec!["Eli".into()]
                ),
            ]
        );
        let order: Vec<Group> = c.groups.iter().map(|g| g.group).collect();
        assert_eq!(order[4..], Group::ALL[1..]);

        // After the stream ends, and before the next starts, the patrons still roll.
        s.close_session(2_000).unwrap();
        let ended = s.credits().unwrap();
        assert!(!ended.live);
        assert_eq!(patron_tiers(&ended), patron_tiers(&c));
    }

    #[test]
    fn a_hidden_patron_or_a_test_pledge_is_never_credited() {
        let d = TempDir::new();
        let mut s = Store::open(&d.0).unwrap();
        s.open_session(1_000).unwrap();
        s.record(StreamEvent {
            test: true,
            ..pledge("1", "Tess", Some("Bench Buddy"))
        })
        .unwrap();
        s.record(StreamEvent {
            user: anon(),
            ..pledge("2", "x", Some("Bench Buddy"))
        })
        .unwrap();
        let c = s.credits().unwrap();
        assert!(c.is_empty(), "{c:?}");
    }

    #[test]
    fn before_any_stream_the_roster_alone_rolls() {
        let d = TempDir::new();
        let mut s = Store::open(&d.0).unwrap();
        assert!(s.credits().is_none());
        s.set_patrons(Some(roster()));
        let c = s.credits().unwrap();
        assert!(!c.live);
        assert_eq!(patron_tiers(&c).len(), 3);
        s.set_patrons(None);
        assert!(s.credits().is_none());
    }

    #[test]
    fn no_stream_yet_means_no_credits() {
        let d = TempDir::new();
        assert!(Store::open(&d.0).unwrap().credits().is_none());
    }
}
