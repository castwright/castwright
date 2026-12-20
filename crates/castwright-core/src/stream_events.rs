// SPDX-License-Identifier: AGPL-3.0-or-later
//! Stream events (Phase 2d, #214): the follows, subs, gifts, cheers, Super Chats and raids
//! from Twitch and YouTube, in one shape, with running totals per stream and a gifter
//! leaderboard.
//!
//! No network code here. The platform clients (EventSub, YouTube live chat, the donation
//! providers) turn what they receive into a [`StreamEvent`] and hand it to a [`Store`]; the API
//! serves what the store holds.
//!
//! **A session is one stream**, go-live to end. Its events go to an append-only JSON-lines file
//! in the state dir (`<dir>/<session id>.jsonl`), and the store replays every file on start: a
//! restart mid-stream keeps the totals and the leaderboard, and a line torn by a crash is
//! skipped, not fatal. Closed sessions feed the all-time leaderboard.
//!
//! Rules the rest of Phase 2d relies on:
//! - **De-dup by `(platform, platform_id)`.** Twitch EventSub can redeliver a message, and a
//!   YouTube reconnect re-sends a page, so the same event may arrive twice.
//! - **Anonymous gifts count toward the totals and show as "Anonymous"**, one row per gift.
//!   They're never merged with each other, or with a named gifter who happens to share an id.
//! - **Test events (`test: true`) never reach the totals or the leaderboard.**
//! - **A removal ([`Removal`]) takes a user off every overlay, not out of the totals** (#259).
//!   When a moderator clears a user's chat (a ban, a timeout), that user's events this stream
//!   are hidden: the API stops serving them, and their name leaves both leaderboards and the
//!   raid list. Their bits, money and gifts stay in the totals and the `session.*` keys,
//!   because the money was real and a goal bar going backwards on air looks broken. When one
//!   message is deleted, only text goes: the event with that id loses its message, or, when
//!   no event has that id (Twitch's sub and bits events carry no chat id), every message of
//!   that user's this stream does. Erring toward less text on air is the safe side. When one
//!   event is removed by its platform id (`event_id`: a YouTube `tombstone`, #256), that event
//!   alone is hidden, under the same rules as a clear.
//! - **A gifted sub or membership names its gift** (#254). Each recipient is its own `sub`
//!   (Twitch) or `member` (YouTube) event with `gifted: true`, and `gift_of` holds the engine
//!   id of the `gift` or `member_gift` it came from. The link sits on the recipient, not as a
//!   list on the gift, so every event stays as it was recorded except for that one field.
//!   YouTube names the gift (`gift_platform_id`), so its link is exact. Twitch doesn't, so
//!   the store links by tier and timing (see [`GIFT_WINDOW_SECS`] for the heuristic and its
//!   limits). A recipient that comes before its gift is linked when the gift arrives, and
//!   [`Session::recipients`] says which. A recipient with no gift found keeps `gift_of`
//!   empty and shows as a row of its own. **Recipients never count**: not in the totals,
//!   not per kind, not on either leaderboard, because the gift already counts them.
//! - **A removal leaves links alone.** A hidden recipient is just one fewer row under its
//!   gift. When the gifter is hidden their gift goes, but the recipients stay: they did
//!   nothing, and a client shows a recipient whose gift it doesn't have as its own row.
//! - **A backfilled YouTube Super Chat counts once** (#257). When its live chat reader starts,
//!   the engine reads `superChatEvents.list` to catch Super Chats sent while it was down.
//!   Those ids differ from the live chat's, so they're kept under [`BACKFILL_PREFIX`] and the
//!   store matches the two sources instead: the same kind, the same channel id, the same
//!   amount and currency, within [`ECHO_WINDOW_SECS`]. Each event stands in for at most one
//!   from the other source, so two equal Super Chats in a row still count twice. Whichever
//!   arrives second is dropped as a duplicate, in either order. A backfilled event from before
//!   the session opened belongs to an earlier stream and is dropped too. Test events never
//!   match.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::credits::{Credits, Roster};

/// What the leaderboard shows for an anonymous gifter.
pub const ANONYMOUS: &str = "Anonymous";

/// Data channel keys for the counts (#215). The platform clients set `viewers.*`, `subs.*` and
/// `followers.*`; the engine sets `session.*` from the open session's totals. `session.*` and
/// `subs.*` are on air by default, `viewers.*` and `followers.*` aren't (`[data] on_air`
/// decides). A viewer's name never becomes a key.
pub mod keys {
    pub const VIEWERS_TWITCH: &str = "viewers.twitch";
    pub const VIEWERS_YOUTUBE: &str = "viewers.youtube";
    pub const VIEWERS_TOTAL: &str = "viewers.total";
    pub const SUBS_TWITCH: &str = "subs.twitch";
    pub const SUBS_YOUTUBE: &str = "subs.youtube";
    pub const FOLLOWERS_TWITCH: &str = "followers.twitch";
    pub const SESSION_BITS: &str = "session.bits";
    pub const SESSION_GIFTS: &str = "session.gifts";
    pub const SESSION_MEMBERS: &str = "session.members";
    pub const SESSION_SUPER_CHATS: &str = "session.super_chats";
}

/// The longest display name, login or user id an event may carry.
pub const MAX_NAME: usize = 100;
/// The longest viewer message an event may carry.
pub const MAX_MESSAGE: usize = 1000;
/// The longest platform id.
pub const MAX_PLATFORM_ID: usize = 200;

/// The `platform_id` prefix of a YouTube Super Chat read from `superChatEvents.list` rather
/// than the live chat (#257). Its id there differs from the chat item's.
pub const BACKFILL_PREFIX: &str = "superChatEvents:";

/// How far apart a backfilled Super Chat and its live chat twin may be dated (#257). Both are
/// YouTube's own timestamps for one purchase, so a minute is generous.
pub const ECHO_WINDOW_SECS: i64 = 60;

/// Where an event came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Twitch,
    Youtube,
    /// Donation providers, scripts and anything else posting to the engine.
    External,
}

/// What happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Follow,
    Sub,
    Resub,
    /// Gifted Twitch subs; the amount's `count` is how many.
    Gift,
    Cheer,
    SuperChat,
    SuperSticker,
    Member,
    MemberMilestone,
    /// Gifted YouTube memberships; the amount's `count` is how many.
    MemberGift,
    Raid,
    Redemption,
    HypeTrain,
    Charity,
    Donation,
    /// Someone bought something: merch or a store item, from StreamElements (#546). Not a tip,
    /// so it adds to no tip total or goal.
    Purchase,
}

impl Kind {
    /// Gifted subs or memberships: these feed the leaderboard.
    pub fn is_gift(self) -> bool {
        matches!(self, Kind::Gift | Kind::MemberGift)
    }
}

/// Who did it. Only these fields are kept: no email, no tokens, nothing else from the payload.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct User {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
    #[serde(default)]
    pub display: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub anonymous: bool,
}

impl User {
    /// The name to show: "Anonymous" when the platform says so (whatever ids came with it).
    pub fn shown(&self) -> &str {
        if self.anonymous {
            return ANONYMOUS;
        }
        match (self.display.is_empty(), &self.login) {
            (false, _) => &self.display,
            (true, Some(login)) if !login.is_empty() => login,
            _ => ANONYMOUS,
        }
    }

    /// The key that makes two events the same person, if there is one.
    pub(crate) fn key(&self) -> Option<String> {
        if self.anonymous {
            return None;
        }
        [
            self.id.as_deref(),
            self.login.as_deref(),
            Some(self.display.as_str()),
        ]
        .into_iter()
        .flatten()
        .find(|s| !s.is_empty())
        .map(str::to_lowercase)
    }
}

/// How much, in whatever unit the kind uses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Amount {
    /// Money in millionths of the currency's unit (YouTube's `amountMicros`), so cents, yen and
    /// three-decimal currencies all fit without rounding. No conversion between currencies.
    Money {
        micros: u64,
        currency: String,
    },
    Bits {
        bits: u64,
    },
    /// Subs and gifts: how many, and the tier or level name if the platform gives one.
    Subs {
        count: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tier: Option<String>,
    },
    /// Raids.
    Viewers {
        viewers: u64,
    },
    /// A hype train: the level reached, its total so far (Twitch's points: bits, with a sub
    /// counted at its price), the goal for the next level, and whether it ended.
    HypeTrain {
        level: u32,
        total: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        goal: Option<u64>,
        #[serde(default, skip_serializing_if = "is_false")]
        ended: bool,
    },
}

/// A channel-points reward, as the platform names it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reward {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// One event, from either platform.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamEvent {
    /// Assigned by the [`Store`]; whatever a producer sends is replaced.
    #[serde(default)]
    pub id: u64,
    /// The platform's own id for the event, used to drop redeliveries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform_id: Option<String>,
    /// When it happened, as the platform reports it (RFC 3339).
    pub at: String,
    pub platform: Platform,
    pub kind: Kind,
    #[serde(default)]
    pub user: User,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amount: Option<Amount>,
    /// A rough value in US cents, for goals and sorting only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usd_cents: Option<u64>,
    /// Free text from the viewer. Off air unless an overlay opts in (#215).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// The gifter's all-time gift count as the platform reports it (Twitch's
    /// `cumulative_total`; absent when anonymous or hidden).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gifter_total: Option<u64>,
    /// A `sub` or `member` that someone else gifted to `user` (#254). It's never counted on
    /// its own: the gift already is. See [`StreamEvent::gift_of`].
    #[serde(default, skip_serializing_if = "is_false")]
    pub gifted: bool,
    /// On a gifted `sub` or `member`: the gift's own `platform_id`, when the platform names it
    /// (YouTube's `associatedMembershipGiftingMessageId`). Twitch never does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gift_platform_id: Option<String>,
    /// On a gifted `sub` or `member`: the engine id of the `gift` or `member_gift` it came
    /// from, once the store has found it. Set by the store only; see the module's rules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gift_of: Option<u64>,
    /// On a `redemption`: which channel-points reward it was (#683), so a rule can pick one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reward: Option<Reward>,
    /// A fake event from `stream-events.test`: shown, never counted.
    #[serde(default, skip_serializing_if = "is_false")]
    pub test: bool,
    /// Ticked off the hit list.
    #[serde(default, skip_serializing_if = "is_false")]
    pub ack: bool,
    /// Taken off the hit list and overlays by a [`Removal`]. Set by the store only.
    #[serde(default, skip_serializing_if = "is_false")]
    pub hidden: bool,
    /// Its message was deleted by a [`Removal`] (and `message` is gone). Set by the store only.
    #[serde(default, skip_serializing_if = "is_false")]
    pub message_removed: bool,
    /// A donation provider's refund, or a cancelled membership (#244): a note on the hit list,
    /// never counted, alerted, credited or shown in a ticker. The original stays counted.
    #[serde(default, skip_serializing_if = "is_false")]
    pub refund: bool,
}

impl StreamEvent {
    /// Read from YouTube's `superChatEvents.list` rather than the live chat (#257).
    pub fn is_backfilled(&self) -> bool {
        self.platform == Platform::Youtube
            && self
                .platform_id
                .as_deref()
                .is_some_and(|p| p.starts_with(BACKFILL_PREFIX))
    }

    /// Checks an event a producer outside the engine sent (`POST /stream-events`): sizes, the
    /// time's shape, and an amount that fits the kind. Says what's wrong.
    pub fn validate(&self) -> std::result::Result<(), String> {
        let too_long = |what: &str, s: &str, max: usize| {
            (s.chars().count() > max).then(|| format!("`{what}` is longer than {max} characters"))
        };
        let names = [
            (
                "user.id",
                self.user.id.as_deref().unwrap_or_default(),
                MAX_NAME,
            ),
            (
                "user.login",
                self.user.login.as_deref().unwrap_or_default(),
                MAX_NAME,
            ),
            ("user.display", self.user.display.as_str(), MAX_NAME),
            (
                "message",
                self.message.as_deref().unwrap_or_default(),
                MAX_MESSAGE,
            ),
            (
                "platform_id",
                self.platform_id.as_deref().unwrap_or_default(),
                MAX_PLATFORM_ID,
            ),
            (
                "gift_platform_id",
                self.gift_platform_id.as_deref().unwrap_or_default(),
                MAX_PLATFORM_ID,
            ),
            (
                "reward.id",
                self.reward
                    .as_ref()
                    .and_then(|r| r.id.as_deref())
                    .unwrap_or_default(),
                MAX_PLATFORM_ID,
            ),
            (
                "reward.title",
                self.reward
                    .as_ref()
                    .and_then(|r| r.title.as_deref())
                    .unwrap_or_default(),
                MAX_NAME,
            ),
        ];
        if let Some(e) = names.iter().find_map(|(w, s, m)| too_long(w, s, *m)) {
            return Err(e);
        }
        if !looks_like_rfc3339(&self.at) {
            return Err(format!(
                "`at` must be an RFC 3339 time like 2026-12-06T20:00:00Z, not `{}`",
                self.at
            ));
        }
        if (self.gifted || self.gift_platform_id.is_some())
            && !matches!(self.kind, Kind::Sub | Kind::Member)
        {
            return Err("only a `sub` or a `member` can be `gifted`".into());
        }
        if self.gift_platform_id.is_some() && !self.gifted {
            return Err("`gift_platform_id` needs `gifted: true`".into());
        }
        use Kind::*;
        let fits = match (&self.amount, self.kind) {
            (None, _) => true,
            (Some(Amount::Bits { .. }), Cheer) => true,
            (
                Some(Amount::Money { .. }),
                SuperChat | SuperSticker | Donation | Charity | Purchase,
            ) => true,
            (
                Some(Amount::Subs { count, .. }),
                Sub | Resub | Gift | Member | MemberMilestone | MemberGift,
            ) => *count > 0,
            (Some(Amount::Viewers { .. }), Raid | HypeTrain) => true,
            (Some(Amount::HypeTrain { .. }), HypeTrain) => true,
            _ => false,
        };
        if !fits {
            return Err(format!(
                "that amount doesn't fit a `{}` event",
                serde_json::to_value(self.kind)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default()
            ));
        }
        if let Some(Amount::Money { currency, .. }) = &self.amount
            && !(currency.len() == 3 && currency.bytes().all(|b| b.is_ascii_alphabetic()))
        {
            return Err(format!("`{currency}` isn't a three-letter currency code"));
        }
        Ok(())
    }

    /// How many subs or memberships a gift event gave (1 if the amount is missing).
    fn gift_count(&self) -> u64 {
        match &self.amount {
            Some(Amount::Subs { count, .. }) => u64::from(*count),
            _ => 1,
        }
    }

    /// The tier or level name of a sub, membership or gift.
    fn tier(&self) -> Option<&str> {
        match &self.amount {
            Some(Amount::Subs { tier, .. }) => tier.as_deref(),
            _ => None,
        }
    }

    /// Whether `recipient` (a gifted sub or member) could have come from this gift: the
    /// platform's own link where it gives one, else Twitch's timing (see [`GIFT_WINDOW_SECS`]).
    fn may_have_given(&self, recipient: &StreamEvent) -> bool {
        if !self.kind.is_gift()
            || self.platform != recipient.platform
            || self.test != recipient.test
        {
            return false;
        }
        match &recipient.gift_platform_id {
            Some(pid) => self.platform_id.as_deref() == Some(pid.as_str()),
            None => {
                recipient.platform == Platform::Twitch
                    && self.tier() == recipient.tier()
                    && match (parse_rfc3339(&self.at), parse_rfc3339(&recipient.at)) {
                        (Some(g), Some(r)) => (r - g).abs() <= GIFT_WINDOW_SECS,
                        _ => false,
                    }
            }
        }
    }
}

/// How far apart, in seconds, a Twitch gift and a gifted sub may be and still be linked.
///
/// Twitch sends a `channel.subscription.gift` (the gifter, a total and a tier) and then one
/// `channel.subscribe` with `is_gift: true` per recipient, which names no gifter. So on Twitch a
/// recipient is linked by timing: to the oldest gift with the same tier, within this many
/// seconds either side (by the messages' timestamps), that still has room (fewer recipients
/// linked than its total). The limits: two gifts of the same tier close together may swap
/// recipients if Twitch interleaves them; a recipient more than this late stays unlinked; and a
/// gift whose recipients never all arrive just has fewer under it.
pub const GIFT_WINDOW_SECS: i64 = 30;

fn is_false(b: &bool) -> bool {
    !*b
}

/// `2026-12-06T20:00:00Z`, with optional fractions and a `±hh:mm` offset. Shape only.
fn looks_like_rfc3339(s: &str) -> bool {
    let b = s.as_bytes();
    let digits =
        |r: std::ops::Range<usize>| b.get(r).is_some_and(|d| d.iter().all(u8::is_ascii_digit));
    b.len() >= 20
        && b.len() <= 40
        && digits(0..4)
        && b[4] == b'-'
        && digits(5..7)
        && b[7] == b'-'
        && digits(8..10)
        && matches!(b[10], b'T' | b't')
        && digits(11..13)
        && b[13] == b':'
        && digits(14..16)
        && b[16] == b':'
        && digits(17..19)
}

/// An RFC 3339 time (as [`looks_like_rfc3339`] takes it) as seconds since the Unix epoch, with
/// any offset applied and fractions dropped.
pub fn parse_rfc3339(s: &str) -> Option<i64> {
    if !looks_like_rfc3339(s) {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
    let secs = n(11..13)? * 3_600 + n(14..16)? * 60 + n(17..19)?;
    let mut rest = &s[19..];
    if let Some(frac) = rest.strip_prefix('.') {
        rest = frac.trim_start_matches(|c: char| c.is_ascii_digit());
    }
    let offset = match rest {
        "Z" | "z" => 0,
        _ => {
            let sign = match rest.as_bytes().first()? {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let (h, mm) = rest[1..].split_once(':')?;
            if h.len() != 2 || mm.len() != 2 {
                return None;
            }
            sign * (h.parse::<i64>().ok()? * 3_600 + mm.parse::<i64>().ok()? * 60)
        }
    };
    // Days since 1970-01-01 from a civil date (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + secs - offset)
}

/// Seconds since the Unix epoch as RFC 3339 UTC, to the second.
pub fn rfc3339(secs: u64) -> String {
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3_600,
        rem % 3_600 / 60,
        rem % 60
    )
}

/// One raid in a session's totals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Raid {
    pub platform: Platform,
    pub from: String,
    pub viewers: u64,
}

/// A session's running totals. Test events are never in here.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Totals {
    /// Events per kind.
    pub counts: BTreeMap<Kind, u64>,
    pub bits: u64,
    /// Money per currency (upper-case ISO code), in micros.
    pub money: BTreeMap<String, u64>,
    /// The sum of the events' `usd_cents` hints.
    pub usd_cents: u64,
    /// Subs and memberships gifted, both platforms.
    pub gifts: u64,
    pub raids: Vec<Raid>,
}

impl Totals {
    /// The `session.*` data keys and their values: bits, subs and memberships gifted, new
    /// members, and Super Chats (stickers included).
    pub fn session_counts(&self) -> [(&'static str, u64); 4] {
        let count = |k: Kind| self.counts.get(&k).copied().unwrap_or(0);
        [
            (keys::SESSION_BITS, self.bits),
            (keys::SESSION_GIFTS, self.gifts),
            (keys::SESSION_MEMBERS, count(Kind::Member)),
            (
                keys::SESSION_SUPER_CHATS,
                count(Kind::SuperChat) + count(Kind::SuperSticker),
            ),
        ]
    }

    fn add(&mut self, e: &StreamEvent) {
        *self.counts.entry(e.kind).or_default() += 1;
        // A purchase is counted, but it's not support money: no money total (#546).
        if e.kind == Kind::Purchase {
            return;
        }
        if let Some(cents) = e.usd_cents {
            self.usd_cents += cents;
        }
        match &e.amount {
            Some(Amount::Bits { bits }) => self.bits += bits,
            Some(Amount::Money { micros, currency }) => {
                *self.money.entry(currency.to_uppercase()).or_default() += micros;
            }
            Some(Amount::Viewers { viewers }) if e.kind == Kind::Raid && !e.hidden => {
                self.raids.push(Raid {
                    platform: e.platform,
                    from: e.user.shown().to_owned(),
                    viewers: *viewers,
                })
            }
            _ => {}
        }
        if e.kind.is_gift() {
            self.gifts += e.gift_count();
        }
    }
}

/// One row of a leaderboard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gifter {
    pub platform: Platform,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    pub display: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub anonymous: bool,
    /// Subs or memberships gifted.
    pub count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum GifterKey {
    Named(Platform, String),
    /// Each anonymous gift is its own row, keyed by the event.
    Anonymous(u64),
}

/// A moderator took a user's chat away (#259). Platform clients send these; the store hides
/// or strips that user's events in the open session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Removal {
    pub platform: Platform,
    /// Whose. Matched like the leaderboard matches gifters: by id, else login, else name.
    pub user: User,
    /// One deleted message (the platform's chat id); `None` clears all of the user's events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    /// One event, by its platform id, hidden whole (#256). A YouTube `tombstone`: the chat item
    /// that *was* the Super Chat or milestone is gone, so the event goes with it. Matched
    /// exactly, so `user` may be empty. Takes precedence over `message_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
}

/// What a [`Removal`] changed: engine ids. Both empty when it touched nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Removed {
    /// Events now hidden: clients drop them.
    pub hidden: Vec<u64>,
    /// Events that lost their message: clients drop the text.
    pub messages: Vec<u64>,
}

impl Removed {
    pub fn is_empty(&self) -> bool {
        self.hidden.is_empty() && self.messages.is_empty()
    }
}

/// One stream: go-live to end.
#[derive(Debug, Clone, Default)]
pub struct Session {
    /// When it opened, in milliseconds since the Unix epoch; also its file name.
    pub id: u64,
    /// Every event, oldest first, test events included.
    pub events: Vec<StreamEvent>,
    pub totals: Totals,
    /// Gifters in order of their first gift.
    gifters: Vec<Gifter>,
    gifter_index: HashMap<GifterKey, usize>,
    seen: HashSet<(Platform, String)>,
    /// Engine ids of events that already stand in for their twin from the other source
    /// (#257), so each matches once.
    paired: HashSet<u64>,
    closed: bool,
}

impl Session {
    fn new(id: u64) -> Self {
        Self {
            id,
            ..Self::default()
        }
    }

    /// Whether this event was already recorded.
    fn is_duplicate(&self, e: &StreamEvent) -> bool {
        e.platform_id
            .as_ref()
            .is_some_and(|pid| self.seen.contains(&(e.platform, pid.clone())))
    }

    /// The engine id of the event that `e` is the other source's copy of (#257): a backfilled
    /// YouTube Super Chat and the same one from the live chat. See the module's rules.
    fn twin_of(&self, e: &StreamEvent) -> Option<u64> {
        if e.platform != Platform::Youtube
            || e.test
            || !matches!(e.kind, Kind::SuperChat | Kind::SuperSticker)
        {
            return None;
        }
        let who = e.user.id.as_deref()?;
        let at = parse_rfc3339(&e.at)?;
        let backfilled = e.is_backfilled();
        self.events
            .iter()
            .filter(|x| {
                x.platform == Platform::Youtube
                    && !x.test
                    && x.kind == e.kind
                    && x.is_backfilled() != backfilled
                    && x.user.id.as_deref() == Some(who)
                    && x.amount == e.amount
                    && !self.paired.contains(&x.id)
            })
            .filter_map(|x| Some((parse_rfc3339(&x.at)?.abs_diff(at), x.id)))
            .filter(|(gap, _)| *gap <= ECHO_WINDOW_SECS as u64)
            .min()
            .map(|(_, id)| id)
    }

    /// A backfilled event from before this session opened: an earlier stream's (#257).
    fn is_stale_backfill(&self, e: &StreamEvent) -> bool {
        e.is_backfilled() && parse_rfc3339(&e.at).is_some_and(|at| at < (self.id / 1000) as i64)
    }

    /// Adds an event; false (and nothing changes) if it's a redelivery.
    fn apply(&mut self, e: StreamEvent) -> bool {
        if self.is_duplicate(&e) {
            return false;
        }
        // Replay: a pair that was recorded twice (dated too far apart at the time) stays as
        // it was, but each side is spent.
        if let Some(twin) = self.twin_of(&e) {
            self.paired.insert(twin);
            self.paired.insert(e.id);
        }
        if let Some(pid) = &e.platform_id {
            self.seen.insert((e.platform, pid.clone()));
        }
        self.count(&e);
        self.events.push(e);
        true
    }

    /// Adds an event to the totals and the leaderboard: never a test, a refund or a gifted sub
    /// (its gift is counted), and a hidden one only to the totals.
    fn count(&mut self, e: &StreamEvent) {
        if !e.test && !e.gifted && !e.refund {
            self.totals.add(e);
            if e.kind.is_gift() && !e.hidden {
                self.add_gift(e);
            }
        }
    }

    /// Applies a removal; says which events changed.
    fn remove(&mut self, r: &Removal) -> Removed {
        let mut out = Removed::default();
        if let Some(pid) = &r.event_id {
            for e in self.events.iter_mut().filter(|e| {
                !e.hidden && e.platform == r.platform && e.platform_id.as_deref() == Some(pid)
            }) {
                e.hidden = true;
                out.hidden.push(e.id);
            }
            if !out.hidden.is_empty() {
                self.recount();
            }
            return out;
        }
        let Some(who) = r.user.key() else {
            return out;
        };
        let theirs =
            |e: &StreamEvent| e.platform == r.platform && e.user.key() == Some(who.clone());
        match &r.message_id {
            None => {
                for e in self.events.iter_mut().filter(|e| !e.hidden && theirs(e)) {
                    e.hidden = true;
                    out.hidden.push(e.id);
                }
            }
            Some(mid) => {
                let exact = self.events.iter().any(|e| {
                    e.platform == r.platform && e.platform_id.as_deref() == Some(mid.as_str())
                });
                for e in self.events.iter_mut().filter(|e| {
                    e.message.is_some()
                        && if exact {
                            e.platform == r.platform
                                && e.platform_id.as_deref() == Some(mid.as_str())
                        } else {
                            theirs(e)
                        }
                }) {
                    e.message = None;
                    e.message_removed = true;
                    out.messages.push(e.id);
                }
            }
        }
        if !out.hidden.is_empty() {
            self.recount();
        }
        out
    }

    /// Totals and leaderboard again from the events, after some were hidden.
    fn recount(&mut self) {
        self.totals = Totals::default();
        self.gifters.clear();
        self.gifter_index.clear();
        let events = std::mem::take(&mut self.events);
        for e in &events {
            self.count(e);
        }
        self.events = events;
    }

    fn add_gift(&mut self, e: &StreamEvent) {
        let key = match e.user.key() {
            Some(k) => GifterKey::Named(e.platform, k),
            None => GifterKey::Anonymous(e.id),
        };
        let anonymous = matches!(key, GifterKey::Anonymous(_));
        let i = *self.gifter_index.entry(key).or_insert_with(|| {
            self.gifters.push(Gifter {
                platform: e.platform,
                user_id: if anonymous { None } else { e.user.id.clone() },
                display: e.user.shown().to_owned(),
                anonymous,
                count: 0,
            });
            self.gifters.len() - 1
        });
        let g = &mut self.gifters[i];
        g.count += e.gift_count();
        if !anonymous {
            // Keep the latest display name: people rename.
            g.display = e.user.shown().to_owned();
        }
    }

    /// How many recipients are linked to the gift with engine id `gift`.
    fn linked(&self, gift: u64) -> u64 {
        self.events
            .iter()
            .filter(|e| e.gift_of == Some(gift))
            .count() as u64
    }

    /// The gift a new gifted sub or member came from, if it's here already: the oldest one that
    /// may have given it and, when linked by timing, still has room.
    fn gift_for(&self, recipient: &StreamEvent) -> Option<u64> {
        if !recipient.gifted {
            return None;
        }
        let exact = recipient.gift_platform_id.is_some();
        self.events
            .iter()
            .find(|g| g.may_have_given(recipient) && (exact || self.linked(g.id) < g.gift_count()))
            .map(|g| g.id)
    }

    /// The earlier gifted subs or members a new gift claims (they arrived first), oldest
    /// first; up to its count when linked by timing.
    fn recipients_for(&self, gift: &StreamEvent) -> Vec<u64> {
        if !gift.kind.is_gift() {
            return Vec::new();
        }
        let mut room = gift.gift_count();
        let mut out = Vec::new();
        for r in &self.events {
            if !r.gifted || r.gift_of.is_some() || !gift.may_have_given(r) {
                continue;
            }
            if r.gift_platform_id.is_none() {
                if room == 0 {
                    continue;
                }
                room -= 1;
            }
            out.push(r.id);
        }
        out
    }

    /// Links earlier recipients to `gift`.
    fn link(&mut self, gift: u64, recipients: &[u64]) {
        for e in self
            .events
            .iter_mut()
            .filter(|e| e.gifted && recipients.contains(&e.id))
        {
            e.gift_of = Some(gift);
        }
    }

    /// The engine ids of the recipients linked to the gift with engine id `gift`, oldest first.
    pub fn recipients(&self, gift: u64) -> Vec<u64> {
        self.events
            .iter()
            .filter(|e| e.gift_of == Some(gift))
            .map(|e| e.id)
            .collect()
    }

    fn ack(&mut self, id: u64, ack: bool) -> bool {
        match self.events.iter_mut().find(|e| e.id == id) {
            Some(e) => {
                e.ack = ack;
                true
            }
            None => false,
        }
    }

    /// This stream's gifters, most gifts first; ties keep the order they first gifted.
    pub fn leaderboard(&self) -> Vec<Gifter> {
        let mut rows = self.gifters.clone();
        rows.sort_by_key(|g| std::cmp::Reverse(g.count));
        rows
    }

    /// Whether the session was ended (only closed sessions come from replay).
    pub fn is_closed(&self) -> bool {
        self.closed
    }
}

/// Gift counts across every session the store has seen.
#[derive(Debug, Default)]
struct AllTime {
    /// What Castwright counted, per named gifter.
    counted: HashMap<(Platform, String), Gifter>,
    /// The highest all-time count a platform reported, per named gifter.
    reported: HashMap<(Platform, String), u64>,
}

impl AllTime {
    fn add_session(&mut self, s: &Session) {
        for (key, &i) in &s.gifter_index {
            let GifterKey::Named(platform, k) = key else {
                continue;
            };
            let g = &s.gifters[i];
            let row = self
                .counted
                .entry((*platform, k.clone()))
                .or_insert_with(|| Gifter {
                    count: 0,
                    ..g.clone()
                });
            row.count += g.count;
            row.display.clone_from(&g.display);
        }
        for e in s
            .events
            .iter()
            .filter(|e| !e.test && !e.hidden && e.kind.is_gift())
        {
            if let (Some(total), Some(k)) = (e.gifter_total, e.user.key()) {
                let best = self.reported.entry((e.platform, k)).or_default();
                *best = (*best).max(total);
            }
        }
    }

    /// The board: what we counted, raised to the platform's own count where it gave one.
    fn board(&self, current: Option<&Session>) -> Vec<Gifter> {
        let mut all = AllTime {
            counted: self.counted.clone(),
            reported: self.reported.clone(),
        };
        if let Some(s) = current {
            all.add_session(s);
        }
        let mut rows: Vec<Gifter> = all
            .counted
            .into_iter()
            .map(|(key, mut g)| {
                if let Some(&reported) = all.reported.get(&key) {
                    g.count = g.count.max(reported);
                }
                g
            })
            .collect();
        rows.sort_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| a.display.to_lowercase().cmp(&b.display.to_lowercase()))
        });
        rows
    }
}

/// What came of [`Store::record`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recorded {
    /// New: the event as stored, with its engine id.
    New(Box<StreamEvent>),
    /// Already recorded this session (same platform and platform id, or a backfilled Super
    /// Chat's live twin, #257), or a backfilled one from an earlier stream: nothing changed.
    Duplicate,
}

/// What [`Store::open`] found on disk.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Replay {
    pub sessions: usize,
    pub events: usize,
    /// Lines that weren't valid: a torn write from a crash, or a hand edit. Skipped.
    pub skipped_lines: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum StreamEventError {
    #[error("no stream session is open")]
    NotLive,
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

type Result<T> = std::result::Result<T, StreamEventError>;

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> StreamEventError + '_ {
    move |source| StreamEventError::Io {
        path: path.to_owned(),
        source,
    }
}

/// One line of a session file.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
enum Line {
    Open {
        at_ms: u64,
    },
    Event(Box<StreamEvent>),
    Ack {
        id: u64,
        ack: bool,
    },
    Remove(Box<Removal>),
    /// Recipients that arrived before their gift, linked when it came.
    Link {
        gift: u64,
        recipients: Vec<u64>,
    },
    Close {
        at_ms: u64,
    },
}

struct OpenSession {
    session: Session,
    file: File,
    path: PathBuf,
}

/// The engine's stream events: the open session (if live) and every past one, on disk.
pub struct Store {
    dir: PathBuf,
    next_id: u64,
    last_session: u64,
    current: Option<OpenSession>,
    all_time: AllTime,
    /// The credits of the last session that ended, for an outro played after the end.
    last_credits: Option<Credits>,
    /// Every active Patreon patron (#689), as the engine last fetched them. Memory only.
    patrons: Option<Roster>,
    replay: Replay,
}

impl Store {
    /// Opens (creating if needed) the store in `dir` and replays every session file in it. A
    /// session that was never closed — the engine stopped mid-stream — is open again.
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir).map_err(io(&dir))?;
        let mut ids: Vec<u64> = std::fs::read_dir(&dir)
            .map_err(io(&dir))?
            .filter_map(|entry| {
                let name = entry.ok()?.file_name();
                name.to_str()?.strip_suffix(".jsonl")?.parse().ok()
            })
            .collect();
        ids.sort_unstable();

        let mut store = Self {
            dir,
            next_id: 1,
            last_session: 0,
            current: None,
            all_time: AllTime::default(),
            last_credits: None,
            patrons: None,
            replay: Replay::default(),
        };
        let last = ids.last().copied();
        for id in ids {
            let path = store.path(id);
            let bytes = std::fs::read(&path).map_err(io(&path))?;
            let session = store.replay_file(id, &bytes);
            store.last_session = id;
            if Some(id) == last && !session.closed {
                let mut file = OpenOptions::new()
                    .append(true)
                    .open(&path)
                    .map_err(io(&path))?;
                // A torn last line stays on a line of its own, so it's the only one lost.
                if bytes.last().is_some_and(|&b| b != b'\n') {
                    file.write_all(b"\n").map_err(io(&path))?;
                }
                store.current = Some(OpenSession {
                    session,
                    file,
                    path,
                });
            } else {
                store.all_time.add_session(&session);
                store.last_credits = Some(Credits::of(&session));
            }
        }
        Ok(store)
    }

    fn path(&self, id: u64) -> PathBuf {
        self.dir.join(format!("{id}.jsonl"))
    }

    fn replay_file(&mut self, id: u64, bytes: &[u8]) -> Session {
        let mut session = Session::new(id);
        self.replay.sessions += 1;
        for raw in bytes.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
            match serde_json::from_slice::<Line>(raw) {
                Ok(Line::Open { .. }) => {}
                Ok(Line::Event(e)) => {
                    self.next_id = self.next_id.max(e.id + 1);
                    if session.apply(*e) {
                        self.replay.events += 1;
                    }
                }
                Ok(Line::Ack { id, ack }) => {
                    session.ack(id, ack);
                }
                Ok(Line::Remove(r)) => {
                    session.remove(&r);
                }
                Ok(Line::Link { gift, recipients }) => {
                    session.link(gift, &recipients);
                }
                Ok(Line::Close { .. }) => session.closed = true,
                Err(_) => self.replay.skipped_lines += 1,
            }
        }
        session
    }

    /// The folder the session files are in.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// What the last [`Store::open`] found on disk.
    pub fn replay(&self) -> &Replay {
        &self.replay
    }

    /// The last engine id handed out (0 before the first). Ids only grow, across sessions and
    /// restarts, so "every event after id N" is a point in time (goals use it, #224).
    pub fn last_id(&self) -> u64 {
        self.next_id - 1
    }

    /// The open session, if live.
    pub fn session(&self) -> Option<&Session> {
        self.current.as_ref().map(|c| &c.session)
    }

    /// Opens a session at go-live (`now_ms`: milliseconds since the Unix epoch). If one is
    /// already open — the engine restarted mid-stream — that one carries on.
    pub fn open_session(&mut self, now_ms: u64) -> Result<&Session> {
        if self.current.is_none() {
            let id = now_ms.max(self.last_session + 1);
            let path = self.path(id);
            let mut file = OpenOptions::new()
                .create_new(true)
                .append(true)
                .open(&path)
                .map_err(io(&path))?;
            append(&mut file, &path, &Line::Open { at_ms: now_ms })?;
            self.last_session = id;
            self.current = Some(OpenSession {
                session: Session::new(id),
                file,
                path,
            });
        }
        Ok(self.session().expect("just opened"))
    }

    /// Ends the open session; its gifts move to the all-time board. Returns its id.
    pub fn close_session(&mut self, now_ms: u64) -> Result<Option<u64>> {
        let Some(mut open) = self.current.take() else {
            return Ok(None);
        };
        if let Err(e) = append(&mut open.file, &open.path, &Line::Close { at_ms: now_ms }) {
            self.current = Some(open);
            return Err(e);
        }
        open.session.closed = true;
        self.all_time.add_session(&open.session);
        self.last_credits = Some(Credits::of(&open.session));
        Ok(Some(open.session.id))
    }

    /// Records an event in the open session and gives it an engine id. Outside a session only
    /// test events are taken (for designing overlays off air); they get an id but aren't kept.
    pub fn record(&mut self, mut e: StreamEvent) -> Result<Recorded> {
        e.ack = false;
        e.hidden = false;
        e.message_removed = false;
        e.gift_of = None;
        let Some(open) = self.current.as_mut() else {
            if e.test {
                e.id = self.next_id;
                self.next_id += 1;
                return Ok(Recorded::New(Box::new(e)));
            }
            return Err(StreamEventError::NotLive);
        };
        if open.session.is_duplicate(&e) || open.session.is_stale_backfill(&e) {
            return Ok(Recorded::Duplicate);
        }
        // The other source's copy of a Super Chat already counted (#257). Not written down:
        // after a restart it matches its twin again, or is a plain duplicate if backfilled.
        if let Some(twin) = open.session.twin_of(&e) {
            open.session.paired.insert(twin);
            if let Some(pid) = e.platform_id.clone() {
                open.session.seen.insert((e.platform, pid));
            }
            return Ok(Recorded::Duplicate);
        }
        e.id = self.next_id;
        e.gift_of = open.session.gift_for(&e);
        append(
            &mut open.file,
            &open.path,
            &Line::Event(Box::new(e.clone())),
        )?;
        self.next_id += 1;
        let earlier = open.session.recipients_for(&e);
        open.session.apply(e.clone());
        // The gift is on disk already; a lost link line only leaves recipients unlinked.
        if !earlier.is_empty()
            && append(
                &mut open.file,
                &open.path,
                &Line::Link {
                    gift: e.id,
                    recipients: earlier.clone(),
                },
            )
            .is_ok()
        {
            open.session.link(e.id, &earlier);
        }
        Ok(Recorded::New(Box::new(e)))
    }

    /// Ticks an event off the hit list (or unticks it). False if the open session has no
    /// event with that id.
    pub fn ack(&mut self, id: u64, ack: bool) -> Result<bool> {
        let Some(open) = self.current.as_mut() else {
            return Ok(false);
        };
        if !open.session.events.iter().any(|e| e.id == id) {
            return Ok(false);
        }
        append(&mut open.file, &open.path, &Line::Ack { id, ack })?;
        Ok(open.session.ack(id, ack))
    }

    /// Applies a moderator's removal to the open session (see the module's rules). Off air,
    /// or when it matches nothing, nothing changes and nothing is written.
    pub fn remove(&mut self, r: &Removal) -> Result<Removed> {
        let Some(open) = self.current.as_mut() else {
            return Ok(Removed::default());
        };
        // Try it on a copy first: a removal that changes nothing isn't worth a line.
        let mut trial = open.session.clone();
        let removed = trial.remove(r);
        if removed.is_empty() {
            return Ok(removed);
        }
        append(
            &mut open.file,
            &open.path,
            &Line::Remove(Box::new(r.clone())),
        )?;
        open.session = trial;
        Ok(removed)
    }

    /// Gifters across every session, this one included, most gifts first. Twitch gifters
    /// start from Twitch's own all-time count; YouTube from when Castwright started counting.
    /// Anonymous gifts aren't on it: they're nobody's.
    pub fn all_time(&self) -> Vec<Gifter> {
        self.all_time.board(self.session())
    }

    /// The credits (#226): the open session's, else the last ended one's, else none. Worked
    /// out from the events on disk, so a restart keeps them. See [`crate::credits`].
    ///
    /// The Patreon roster ([`Store::set_patrons`]) is merged in, so patrons roll after the end too.
    pub fn credits(&self) -> Option<Credits> {
        let c = match self.session() {
            Some(s) => Credits::of(s),
            None => match (&self.last_credits, &self.patrons) {
                (Some(c), _) => c.clone(),
                // Before the first stream, the patrons alone.
                (None, Some(_)) => Credits {
                    session: 0,
                    live: false,
                    groups: Vec::new(),
                },
                (None, None) => return None,
            },
        };
        Some(c.with_roster(self.patrons.as_ref()))
    }

    /// Keeps the latest Patreon roster for the credits (#689). Returns whether it changed.
    pub fn set_patrons(&mut self, roster: Option<Roster>) -> bool {
        if self.patrons == roster {
            return false;
        }
        self.patrons = roster;
        true
    }
}

fn append(file: &mut File, path: &Path, line: &Line) -> Result<()> {
    let mut buf = serde_json::to_vec(line).expect("a session line always serializes");
    buf.push(b'\n');
    file.write_all(&buf).map_err(io(path))?;
    file.sync_data().map_err(io(path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let d = std::env::temp_dir().join(format!(
                "cw-stream-events-{}-{}",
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
            id: Some(format!("id-{name}")),
            login: Some(name.to_lowercase()),
            display: name.to_owned(),
            anonymous: false,
        }
    }

    fn ev(platform: Platform, kind: Kind, pid: &str, user: User) -> StreamEvent {
        StreamEvent {
            id: 0,
            platform_id: Some(pid.to_owned()),
            at: "2026-12-06T20:00:00Z".to_owned(),
            platform,
            kind,
            user,
            amount: None,
            usd_cents: None,
            message: None,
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

    fn gift(platform: Platform, pid: &str, user: User, count: u32) -> StreamEvent {
        let kind = match platform {
            Platform::Youtube => Kind::MemberGift,
            _ => Kind::Gift,
        };
        StreamEvent {
            amount: Some(Amount::Subs { count, tier: None }),
            ..ev(platform, kind, pid, user)
        }
    }

    fn cheer(pid: &str, bits: u64) -> StreamEvent {
        StreamEvent {
            amount: Some(Amount::Bits { bits }),
            ..ev(Platform::Twitch, Kind::Cheer, pid, user("Cheerer"))
        }
    }

    fn live(dir: &TempDir) -> Store {
        let mut s = Store::open(&dir.0).unwrap();
        s.open_session(1_000).unwrap();
        s
    }

    #[test]
    fn a_redelivered_event_is_recorded_once() {
        let d = TempDir::new();
        let mut s = live(&d);
        assert!(matches!(
            s.record(cheer("m1", 100)).unwrap(),
            Recorded::New(_)
        ));
        assert_eq!(s.record(cheer("m1", 100)).unwrap(), Recorded::Duplicate);
        let t = &s.session().unwrap().totals;
        assert_eq!(t.bits, 100);
        assert_eq!(t.counts[&Kind::Cheer], 1);
        assert_eq!(s.session().unwrap().events.len(), 1);
    }

    #[test]
    fn de_dup_is_per_platform_and_needs_a_platform_id() {
        let d = TempDir::new();
        let mut s = live(&d);
        let tw = ev(Platform::Twitch, Kind::Follow, "same", user("A"));
        let yt = ev(Platform::Youtube, Kind::Member, "same", user("A"));
        let mut ext = ev(Platform::External, Kind::Donation, "x", user("B"));
        ext.platform_id = None;
        for e in [tw, yt, ext.clone(), ext] {
            assert!(matches!(s.record(e).unwrap(), Recorded::New(_)));
        }
        assert_eq!(s.session().unwrap().events.len(), 4);
    }

    #[test]
    fn engine_ids_are_assigned_and_increase() {
        let d = TempDir::new();
        let mut s = live(&d);
        let mut e = cheer("a", 1);
        e.id = 999;
        let Recorded::New(a) = s.record(e).unwrap() else {
            panic!()
        };
        let Recorded::New(b) = s.record(cheer("b", 1)).unwrap() else {
            panic!()
        };
        assert_eq!((a.id, b.id), (1, 2));
    }

    #[test]
    fn anonymous_gifts_count_but_are_never_one_person() {
        let d = TempDir::new();
        let mut s = live(&d);
        let anon = User {
            anonymous: true,
            ..User::default()
        };
        // Twitch may send an id with an anonymous gift: it still isn't that person's.
        let anon_with_id = User {
            anonymous: true,
            ..user("Pat")
        };
        s.record(gift(Platform::Twitch, "g1", anon.clone(), 5))
            .unwrap();
        s.record(gift(Platform::Twitch, "g2", anon, 1)).unwrap();
        s.record(gift(Platform::Twitch, "g3", anon_with_id, 10))
            .unwrap();
        s.record(gift(Platform::Twitch, "g4", user("Pat"), 2))
            .unwrap();

        let session = s.session().unwrap();
        assert_eq!(session.totals.gifts, 18);
        let board = session.leaderboard();
        assert_eq!(board.len(), 4, "{board:?}");
        let rows: Vec<(&str, u64, bool)> = board
            .iter()
            .map(|g| (g.display.as_str(), g.count, g.anonymous))
            .collect();
        assert_eq!(
            rows,
            [
                (ANONYMOUS, 10, true),
                (ANONYMOUS, 5, true),
                ("Pat", 2, false),
                (ANONYMOUS, 1, true),
            ]
        );
        assert!(
            board
                .iter()
                .filter(|g| g.anonymous)
                .all(|g| g.user_id.is_none())
        );
        // And none of them reach the all-time board.
        assert_eq!(s.all_time().len(), 1);
    }

    #[test]
    fn the_leaderboard_ranks_both_platforms_and_keeps_first_gift_order_on_ties() {
        let d = TempDir::new();
        let mut s = live(&d);
        s.record(gift(Platform::Youtube, "y1", user("Yan"), 3))
            .unwrap();
        s.record(gift(Platform::Twitch, "t1", user("Tia"), 3))
            .unwrap();
        s.record(gift(Platform::Twitch, "t2", user("Max"), 1))
            .unwrap();
        s.record(gift(Platform::Twitch, "t3", user("Max"), 5))
            .unwrap();
        let board = s.session().unwrap().leaderboard();
        let names: Vec<_> = board
            .iter()
            .map(|g| (g.display.as_str(), g.count))
            .collect();
        assert_eq!(names, [("Max", 6), ("Yan", 3), ("Tia", 3)]);
    }

    #[test]
    fn test_events_are_kept_but_never_counted() {
        let d = TempDir::new();
        let mut s = live(&d);
        let mut e = gift(Platform::Twitch, "t1", user("Tester"), 50);
        e.test = true;
        let Recorded::New(e) = s.record(e).unwrap() else {
            panic!()
        };
        assert!(s.ack(e.id, true).unwrap());
        let session = s.session().unwrap();
        assert_eq!(session.totals, Totals::default());
        assert!(session.leaderboard().is_empty());
        assert_eq!(session.events.len(), 1);
    }

    #[test]
    fn off_air_only_test_events_are_taken() {
        let d = TempDir::new();
        let mut s = Store::open(&d.0).unwrap();
        assert!(matches!(
            s.record(cheer("c", 1)),
            Err(StreamEventError::NotLive)
        ));
        let mut e = cheer("c", 1);
        e.test = true;
        let Recorded::New(e) = s.record(e).unwrap() else {
            panic!()
        };
        assert!(e.id > 0);
        assert!(s.session().is_none());
    }

    #[test]
    fn totals_survive_a_restart_mid_stream() {
        let d = TempDir::new();
        {
            let mut s = live(&d);
            s.record(cheer("c1", 100)).unwrap();
            s.record(gift(Platform::Twitch, "g1", user("Max"), 5))
                .unwrap();
            let mut sc = ev(Platform::Youtube, Kind::SuperChat, "sc1", user("Yan"));
            sc.amount = Some(Amount::Money {
                micros: 5_000_000,
                currency: "usd".into(),
            });
            sc.usd_cents = Some(500);
            s.record(sc).unwrap();
        }
        let mut s = Store::open(&d.0).unwrap();
        let id = s.session().expect("still live after a restart").id;
        // A redelivery straddling the restart is still a duplicate.
        assert_eq!(s.record(cheer("c1", 100)).unwrap(), Recorded::Duplicate);
        s.record(cheer("c2", 50)).unwrap();
        s.record(gift(Platform::Twitch, "g2", user("Max"), 1))
            .unwrap();
        // Opening at go-live again carries on the same session.
        assert_eq!(s.open_session(9_999).unwrap().id, id);

        let session = s.session().unwrap();
        let t = &session.totals;
        assert_eq!(t.bits, 150);
        assert_eq!(t.gifts, 6);
        assert_eq!(t.money["USD"], 5_000_000);
        assert_eq!(t.usd_cents, 500);
        assert_eq!(t.counts[&Kind::Cheer], 2);
        assert_eq!(session.leaderboard()[0].count, 6);
        let ids: Vec<u64> = session.events.iter().map(|e| e.id).collect();
        assert_eq!(ids, [1, 2, 3, 4, 5], "ids carry on after a restart");
    }

    #[test]
    fn a_torn_last_line_is_skipped_and_later_writes_survive() {
        let d = TempDir::new();
        let path = {
            let mut s = live(&d);
            s.record(cheer("c1", 100)).unwrap();
            let id = s.session().unwrap().id;
            d.0.join(format!("{id}.jsonl"))
        };
        // A crash mid-write: half a line, no newline.
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(br#"{"t":"event","id":2,"at":"2026-12-06T2"#)
            .unwrap();
        drop(f);

        let mut s = Store::open(&d.0).unwrap();
        assert_eq!(s.replay().skipped_lines, 1);
        assert_eq!(s.session().unwrap().totals.bits, 100);
        s.record(cheer("c2", 7)).unwrap();
        drop(s);

        let s = Store::open(&d.0).unwrap();
        assert_eq!(s.replay().skipped_lines, 1, "only the torn line is lost");
        assert_eq!(s.session().unwrap().totals.bits, 107);
    }

    #[test]
    fn a_malformed_line_in_the_middle_is_skipped() {
        let d = TempDir::new();
        std::fs::create_dir_all(&d.0).unwrap();
        let good = serde_json::to_string(&Line::Event(Box::new(StreamEvent {
            id: 4,
            ..cheer("c1", 10)
        })))
        .unwrap();
        std::fs::write(
            d.0.join("5.jsonl"),
            format!("{{\"t\":\"open\",\"at_ms\":5}}\nnot json\n{{\"t\":\"mystery\"}}\n{good}\n"),
        )
        .unwrap();
        let mut s = Store::open(&d.0).unwrap();
        assert_eq!(s.replay().skipped_lines, 2);
        assert_eq!(s.session().unwrap().totals.bits, 10);
        let Recorded::New(e) = s.record(cheer("c2", 1)).unwrap() else {
            panic!()
        };
        assert_eq!(e.id, 5);
    }

    #[test]
    fn acks_survive_a_restart() {
        let d = TempDir::new();
        {
            let mut s = live(&d);
            let Recorded::New(e) = s.record(cheer("c1", 1)).unwrap() else {
                panic!()
            };
            assert!(s.ack(e.id, true).unwrap());
            assert!(!s.ack(999, true).unwrap());
        }
        let s = Store::open(&d.0).unwrap();
        assert!(s.session().unwrap().events[0].ack);
    }

    #[test]
    fn a_closed_session_stays_closed_and_the_next_one_starts_empty() {
        let d = TempDir::new();
        {
            let mut s = live(&d);
            s.record(cheer("c1", 100)).unwrap();
            assert!(s.close_session(2_000).unwrap().is_some());
            assert!(s.session().is_none());
        }
        let mut s = Store::open(&d.0).unwrap();
        assert!(s.session().is_none());
        // Same clock reading as the last one: still a new file.
        let id = s.open_session(1_000).unwrap().id;
        assert!(id > 1_000);
        assert_eq!(s.session().unwrap().totals, Totals::default());
        // A new stream may see the same platform id again.
        assert!(matches!(
            s.record(cheer("c1", 1)).unwrap(),
            Recorded::New(_)
        ));
    }

    #[test]
    fn all_time_adds_up_sessions_and_takes_twitchs_own_count() {
        let d = TempDir::new();
        {
            let mut s = live(&d);
            let mut g = gift(Platform::Twitch, "t1", user("Max"), 5);
            g.gifter_total = Some(40);
            s.record(g).unwrap();
            s.record(gift(Platform::Youtube, "y1", user("Yan"), 3))
                .unwrap();
            s.close_session(2_000).unwrap();
        }
        let mut s = Store::open(&d.0).unwrap();
        s.open_session(3_000).unwrap();
        s.record(gift(Platform::Youtube, "y2", user("Yan"), 2))
            .unwrap();
        // Twitch's count can be hidden (null) on a later gift: keep the best we've seen.
        s.record(gift(Platform::Twitch, "t2", user("Max"), 1))
            .unwrap();
        s.record(gift(Platform::Twitch, "t3", user("Tia"), 4))
            .unwrap();

        let board: Vec<_> = s
            .all_time()
            .into_iter()
            .map(|g| (g.platform, g.display, g.count))
            .collect();
        assert_eq!(
            board,
            [
                (Platform::Twitch, "Max".to_owned(), 40),
                (Platform::Youtube, "Yan".to_owned(), 5),
                (Platform::Twitch, "Tia".to_owned(), 4),
            ]
        );
    }

    #[test]
    fn amounts_have_the_shapes_the_api_documents() {
        let cases = [
            (
                Amount::Money {
                    micros: 2_000_000,
                    currency: "EUR".into(),
                },
                r#"{"micros":2000000,"currency":"EUR"}"#,
            ),
            (Amount::Bits { bits: 100 }, r#"{"bits":100}"#),
            (
                Amount::Subs {
                    count: 5,
                    tier: Some("1000".into()),
                },
                r#"{"count":5,"tier":"1000"}"#,
            ),
            (Amount::Viewers { viewers: 42 }, r#"{"viewers":42}"#),
        ];
        for (amount, json) in cases {
            assert_eq!(serde_json::to_string(&amount).unwrap(), json);
            assert_eq!(serde_json::from_str::<Amount>(json).unwrap(), amount);
        }
    }

    #[test]
    fn an_event_round_trips_and_leaves_empty_fields_out() {
        let e = StreamEvent {
            id: 7,
            ..ev(Platform::Youtube, Kind::SuperSticker, "s1", user("Yan"))
        };
        let json = serde_json::to_value(&e).unwrap();
        assert_eq!(json["kind"], "super_sticker");
        assert_eq!(json["platform"], "youtube");
        assert!(json.get("message").is_none());
        assert!(json.get("test").is_none());
        assert_eq!(serde_json::from_value::<StreamEvent>(json).unwrap(), e);
    }

    #[test]
    fn session_counts_come_from_the_totals() {
        let d = TempDir::new();
        let mut s = live(&d);
        s.record(cheer("c1", 250)).unwrap();
        s.record(gift(Platform::Twitch, "g1", user("Max"), 5))
            .unwrap();
        s.record(gift(Platform::Youtube, "g2", user("Yan"), 2))
            .unwrap();
        s.record(ev(Platform::Youtube, Kind::Member, "m1", user("Mo")))
            .unwrap();
        s.record(ev(Platform::Youtube, Kind::SuperChat, "sc1", user("Sy")))
            .unwrap();
        s.record(ev(Platform::Youtube, Kind::SuperSticker, "ss1", user("Sy")))
            .unwrap();
        assert_eq!(
            s.session().unwrap().totals.session_counts(),
            [
                (keys::SESSION_BITS, 250),
                (keys::SESSION_GIFTS, 7),
                (keys::SESSION_MEMBERS, 1),
                (keys::SESSION_SUPER_CHATS, 2),
            ]
        );
    }

    #[test]
    fn validation_checks_sizes_times_and_amounts() {
        let ok = cheer("c1", 10);
        assert_eq!(ok.validate(), Ok(()));
        let mut offset = ok.clone();
        offset.at = "2026-12-06T20:00:00.123+01:00".into();
        assert_eq!(offset.validate(), Ok(()));

        let mut long = ok.clone();
        long.user.display = "x".repeat(MAX_NAME + 1);
        assert!(long.validate().unwrap_err().contains("user.display"));
        let mut msg = ok.clone();
        msg.message = Some("y".repeat(MAX_MESSAGE + 1));
        assert!(msg.validate().unwrap_err().contains("message"));
        let mut when = ok.clone();
        when.at = "yesterday".into();
        assert!(when.validate().unwrap_err().contains("RFC 3339"));

        let mut bits_on_a_follow = ok.clone();
        bits_on_a_follow.kind = Kind::Follow;
        assert!(
            bits_on_a_follow
                .validate()
                .unwrap_err()
                .contains("`follow`")
        );
        let mut no_gifts = gift(Platform::External, "g", user("A"), 0);
        no_gifts.kind = Kind::Gift;
        assert!(no_gifts.validate().is_err());
        let mut money = ev(Platform::External, Kind::Donation, "d", user("A"));
        money.amount = Some(Amount::Money {
            micros: 1,
            currency: "dollars".into(),
        });
        assert!(money.validate().unwrap_err().contains("currency"));
        money.amount = Some(Amount::Money {
            micros: 1,
            currency: "cad".into(),
        });
        assert_eq!(money.validate(), Ok(()));
    }

    #[test]
    fn dates_are_rfc3339_utc() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_796_274_035), "2026-12-03T05:00:35Z");
        assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
        assert!(looks_like_rfc3339(&rfc3339(1_796_274_035)));
    }

    fn clear(platform: Platform, who: User) -> Removal {
        Removal {
            platform,
            user: who,
            message_id: None,
            event_id: None,
        }
    }

    fn said(e: StreamEvent, text: &str) -> StreamEvent {
        StreamEvent {
            message: Some(text.to_owned()),
            ..e
        }
    }

    #[test]
    fn a_cleared_user_leaves_the_boards_but_their_money_stays_counted() {
        let d = TempDir::new();
        let mut s = live(&d);
        s.record(gift(Platform::Twitch, "g1", user("Troll"), 5))
            .unwrap();
        s.record(gift(Platform::Twitch, "g2", user("Pat"), 2))
            .unwrap();
        let mut raid = ev(Platform::Twitch, Kind::Raid, "r1", user("Troll"));
        raid.amount = Some(Amount::Viewers { viewers: 9 });
        s.record(raid).unwrap();
        s.record(StreamEvent {
            user: user("Troll"),
            ..cheer("c1", 100)
        })
        .unwrap();
        // Same name on YouTube: another person.
        s.record(ev(Platform::Youtube, Kind::Member, "y1", user("Troll")))
            .unwrap();
        let anon = User {
            anonymous: true,
            ..user("Troll")
        };
        s.record(gift(Platform::Twitch, "g3", anon, 1)).unwrap();

        let removed = s.remove(&clear(Platform::Twitch, user("Troll"))).unwrap();
        assert_eq!(removed.hidden, [1, 3, 4]);
        assert!(removed.messages.is_empty());

        let session = s.session().unwrap();
        let shown: Vec<u64> = session
            .events
            .iter()
            .filter(|e| !e.hidden)
            .map(|e| e.id)
            .collect();
        assert_eq!(shown, [2, 5, 6], "anonymous gifts are nobody's to remove");
        let t = &session.totals;
        assert_eq!((t.gifts, t.bits, t.counts[&Kind::Raid]), (8, 100, 1));
        assert!(t.raids.is_empty(), "the raider's name is off the list");
        let board: Vec<_> = session
            .leaderboard()
            .into_iter()
            .map(|g| (g.display, g.count))
            .collect();
        assert_eq!(board, [("Pat".to_owned(), 2), (ANONYMOUS.to_owned(), 1)]);
        assert!(s.all_time().iter().all(|g| g.display != "Troll"));

        // Again: nothing left to hide, and nothing written.
        assert!(
            s.remove(&clear(Platform::Twitch, user("Troll")))
                .unwrap()
                .is_empty()
        );
        // Later events from them show: a timeout ends.
        let Recorded::New(e) = s
            .record(gift(Platform::Twitch, "g4", user("Troll"), 1))
            .unwrap()
        else {
            panic!()
        };
        assert!(!e.hidden);
        assert_eq!(s.session().unwrap().leaderboard()[0].display, "Pat");
    }

    #[test]
    fn removals_survive_a_restart_and_the_closed_session() {
        let d = TempDir::new();
        {
            let mut s = live(&d);
            s.record(gift(Platform::Twitch, "g1", user("Troll"), 5))
                .unwrap();
            s.record(said(cheer("c1", 10), "rude")).unwrap();
            s.remove(&clear(Platform::Twitch, user("Troll"))).unwrap();
            s.remove(&Removal {
                platform: Platform::Twitch,
                user: user("Cheerer"),
                message_id: Some("chat-9".into()),
                event_id: None,
            })
            .unwrap();
        }
        let mut s = Store::open(&d.0).unwrap();
        let session = s.session().unwrap();
        assert!(session.events[0].hidden);
        assert_eq!(session.events[1].message, None);
        assert!(session.events[1].message_removed);
        assert_eq!(session.totals.gifts, 5);
        assert!(session.leaderboard().is_empty());
        s.close_session(2_000).unwrap();
        drop(s);
        let s = Store::open(&d.0).unwrap();
        assert!(s.all_time().is_empty(), "{:?}", s.all_time());
    }

    #[test]
    fn a_deleted_message_strips_text_only() {
        let d = TempDir::new();
        let mut s = live(&d);
        // YouTube: the Super Chat's id is its chat id.
        let mut sc1 = said(
            ev(Platform::Youtube, Kind::SuperChat, "chat-1", user("Yan")),
            "one",
        );
        sc1.usd_cents = Some(500);
        s.record(sc1).unwrap();
        s.record(said(
            ev(Platform::Youtube, Kind::SuperChat, "chat-2", user("Yan")),
            "two",
        ))
        .unwrap();
        let one = |mid: &str| Removal {
            platform: Platform::Youtube,
            user: user("Yan"),
            message_id: Some(mid.into()),
            event_id: None,
        };
        let removed = s.remove(&one("chat-1")).unwrap();
        assert_eq!(
            removed,
            Removed {
                hidden: vec![],
                messages: vec![1]
            }
        );
        let session = s.session().unwrap();
        assert_eq!(session.events[0].message, None);
        assert!(!session.events[0].hidden, "the Super Chat still happened");
        assert_eq!(session.events[1].message.as_deref(), Some("two"));
        assert_eq!(session.totals.usd_cents, 500);

        // Twitch: resubs and bits carry no chat id, so any deleted line of theirs strips all.
        s.record(said(
            ev(Platform::Twitch, Kind::Resub, "t1", user("Tia")),
            "hi",
        ))
        .unwrap();
        s.record(ev(Platform::Twitch, Kind::Follow, "t2", user("Tia")))
            .unwrap();
        s.record(said(
            ev(Platform::Twitch, Kind::Resub, "t3", user("Max")),
            "yo",
        ))
        .unwrap();
        let removed = s
            .remove(&Removal {
                platform: Platform::Twitch,
                user: user("Tia"),
                message_id: Some("some-chat-line".into()),
                event_id: None,
            })
            .unwrap();
        assert_eq!(removed.messages, [3]);
        assert_eq!(
            s.session().unwrap().events[4].message.as_deref(),
            Some("yo")
        );
    }

    #[test]
    fn a_removed_event_is_hidden_whole_by_its_platform_id() {
        let d = TempDir::new();
        {
            let mut s = live(&d);
            let mut sc = said(
                ev(Platform::Youtube, Kind::SuperChat, "chat-1", user("Yan")),
                "gone",
            );
            sc.usd_cents = Some(500);
            s.record(sc).unwrap();
            s.record(gift(Platform::Youtube, "chat-2", user("Yan"), 3))
                .unwrap();
            // Same id on Twitch: another event.
            s.record(ev(Platform::Twitch, Kind::Follow, "chat-1", user("Yan")))
                .unwrap();
            let tombstone = Removal {
                platform: Platform::Youtube,
                user: User::default(),
                message_id: None,
                event_id: Some("chat-1".into()),
            };
            assert_eq!(s.remove(&tombstone).unwrap().hidden, [1]);
            assert!(s.remove(&tombstone).unwrap().is_empty(), "already hidden");
            let gone = Removal {
                event_id: Some("chat-2".into()),
                ..tombstone
            };
            assert_eq!(s.remove(&gone).unwrap().hidden, [2]);
        }
        // Kept across a restart, with the money still counted.
        let s = Store::open(&d.0).unwrap();
        let session = s.session().unwrap();
        let hidden: Vec<_> = session.events.iter().map(|e| e.hidden).collect();
        assert_eq!(hidden, [true, true, false]);
        assert_eq!(session.totals.usd_cents, 500);
        assert_eq!(session.totals.gifts, 3);
        assert!(session.leaderboard().is_empty());
    }

    #[test]
    fn removals_off_air_or_for_nobody_change_nothing() {
        let d = TempDir::new();
        let mut s = Store::open(&d.0).unwrap();
        assert!(
            s.remove(&clear(Platform::Twitch, user("A")))
                .unwrap()
                .is_empty()
        );
        let mut s = live(&d);
        s.record(cheer("c1", 1)).unwrap();
        assert!(
            s.remove(&clear(Platform::Twitch, User::default()))
                .unwrap()
                .is_empty()
        );
        let anon = User {
            anonymous: true,
            ..User::default()
        };
        assert!(s.remove(&clear(Platform::Twitch, anon)).unwrap().is_empty());
    }

    #[test]
    fn producers_cannot_send_hidden_or_stripped_events() {
        let d = TempDir::new();
        let mut s = live(&d);
        let mut e = said(cheer("c1", 1), "hi");
        e.hidden = true;
        e.message_removed = true;
        let Recorded::New(e) = s.record(e).unwrap() else {
            panic!()
        };
        assert!(!e.hidden && !e.message_removed);
    }

    #[test]
    fn a_hype_train_carries_its_level_and_total() {
        let a = Amount::HypeTrain {
            level: 3,
            total: 1200,
            goal: Some(1800),
            ended: false,
        };
        let json = r#"{"level":3,"total":1200,"goal":1800}"#;
        assert_eq!(serde_json::to_string(&a).unwrap(), json);
        assert_eq!(serde_json::from_str::<Amount>(json).unwrap(), a);
        let end: Amount = serde_json::from_str(r#"{"level":4,"total":2000,"ended":true}"#).unwrap();
        assert!(matches!(end, Amount::HypeTrain { ended: true, .. }));
        let mut e = ev(Platform::Twitch, Kind::HypeTrain, "h1", User::default());
        e.amount = Some(a.clone());
        assert_eq!(e.validate(), Ok(()));
        e.kind = Kind::Cheer;
        assert!(e.validate().is_err());
        // Not money, bits or gifts: no totals change.
        let d = TempDir::new();
        let mut s = live(&d);
        s.record(StreamEvent {
            amount: Some(a),
            ..ev(Platform::Twitch, Kind::HypeTrain, "h1", User::default())
        })
        .unwrap();
        let t = &s.session().unwrap().totals;
        assert_eq!((t.bits, t.gifts, t.usd_cents), (0, 0, 0));
    }

    #[test]
    fn raids_are_listed_with_their_viewers() {
        let d = TempDir::new();
        let mut s = live(&d);
        let mut r = ev(Platform::Twitch, Kind::Raid, "r1", user("Raider"));
        r.amount = Some(Amount::Viewers { viewers: 120 });
        s.record(r).unwrap();
        assert_eq!(
            s.session().unwrap().totals.raids,
            [Raid {
                platform: Platform::Twitch,
                from: "Raider".into(),
                viewers: 120
            }]
        );
    }

    // ---------- gift recipients (#254) ----------

    fn at(secs: u64) -> String {
        rfc3339(1_765_051_200 + secs)
    }

    fn tier1(e: StreamEvent, secs: u64) -> StreamEvent {
        let count = match e.amount {
            Some(Amount::Subs { count, .. }) => count,
            _ => 1,
        };
        StreamEvent {
            at: at(secs),
            amount: Some(Amount::Subs {
                count,
                tier: Some("Tier 1".into()),
            }),
            ..e
        }
    }

    /// A gifted sub (Twitch) or membership (YouTube) for `name`.
    fn recipient(platform: Platform, pid: &str, name: &str, gift: Option<&str>) -> StreamEvent {
        let kind = match platform {
            Platform::Youtube => Kind::Member,
            _ => Kind::Sub,
        };
        StreamEvent {
            amount: Some(Amount::Subs {
                count: 1,
                tier: None,
            }),
            gifted: true,
            gift_platform_id: gift.map(str::to_owned),
            ..ev(platform, kind, pid, user(name))
        }
    }

    fn rec(s: &mut Store, e: StreamEvent) -> StreamEvent {
        match s.record(e).unwrap() {
            Recorded::New(e) => *e,
            Recorded::Duplicate => panic!("not a duplicate"),
        }
    }

    #[test]
    fn a_refund_is_on_the_list_but_never_counted() {
        let d = TempDir::new();
        let mut s = live(&d);
        let tip = |pid: &str| StreamEvent {
            amount: Some(Amount::Money {
                micros: 15_000_000,
                currency: "USD".into(),
            }),
            usd_cents: Some(1500),
            ..ev(Platform::External, Kind::Donation, pid, user("Alex"))
        };
        rec(&mut s, tip("bmac:donation.created:1"));
        let refund = rec(
            &mut s,
            StreamEvent {
                refund: true,
                message: Some("Refunded".into()),
                ..tip("bmac:donation.refunded:1")
            },
        );
        assert!(refund.refund);
        let session = s.session().unwrap();
        assert_eq!(session.events.len(), 2, "both are on the hit list");
        let t = &session.totals;
        assert_eq!(t.counts.get(&Kind::Donation), Some(&1));
        assert_eq!(
            t.usd_cents, 1500,
            "the original stays counted, the refund adds nothing"
        );
        assert_eq!(t.money.get("USD"), Some(&15_000_000));
        // A restart counts it the same way.
        drop(s);
        let s = Store::open(&d.0).unwrap();
        assert_eq!(s.session().unwrap().totals.usd_cents, 1500);
        // Nor does it earn a name in the credits.
        let credits = serde_json::to_string(&s.credits()).unwrap();
        assert_eq!(credits.matches("Alex").count(), 1, "{credits}");
    }

    #[test]
    fn a_purchase_is_counted_but_adds_no_money() {
        let d = TempDir::new();
        let mut s = live(&d);
        let mut p = ev(Platform::External, Kind::Purchase, "p1", user("Buyer"));
        p.amount = Some(Amount::Money {
            micros: 35_000_000,
            currency: "USD".into(),
        });
        p.usd_cents = Some(3500);
        rec(&mut s, p);
        let t = &s.session().unwrap().totals;
        assert_eq!(t.counts.get(&Kind::Purchase), Some(&1));
        assert_eq!((t.usd_cents, t.money.get("USD")), (0, None));
    }

    #[test]
    fn a_twitch_gift_takes_the_recipients_that_follow_up_to_its_total() {
        let d = TempDir::new();
        let mut s = live(&d);
        let g = rec(
            &mut s,
            tier1(gift(Platform::Twitch, "g", user("Gifter"), 3), 0),
        );
        let r: Vec<_> = (1..=4)
            .map(|i| {
                let e = recipient(Platform::Twitch, &format!("r{i}"), &format!("R{i}"), None);
                rec(&mut s, tier1(e, i))
            })
            .collect();
        let links: Vec<_> = r.iter().map(|e| e.gift_of).collect();
        assert_eq!(
            links,
            [Some(g.id), Some(g.id), Some(g.id), None],
            "three fit; the fourth finds the gift full"
        );
        let session = s.session().unwrap();
        assert_eq!(session.recipients(g.id), [r[0].id, r[1].id, r[2].id]);
        // Counted once, by the gift.
        let t = &session.totals;
        assert_eq!(t.gifts, 3);
        assert_eq!(t.counts.get(&Kind::Sub), None, "recipients never count");
        assert_eq!(t.counts[&Kind::Gift], 1);
        assert_eq!(t.usd_cents, 0);
        assert_eq!(session.leaderboard()[0].count, 3);
        assert_eq!(session.leaderboard().len(), 1, "recipients aren't gifters");
        assert_eq!(s.all_time()[0].count, 3);
    }

    #[test]
    fn a_twitch_recipient_with_no_gift_in_the_window_stays_unlinked() {
        let d = TempDir::new();
        let mut s = live(&d);
        let g = rec(
            &mut s,
            tier1(gift(Platform::Twitch, "g", user("Gifter"), 5), 0),
        );
        let late = recipient(Platform::Twitch, "late", "Late", None);
        let late = rec(&mut s, tier1(late, GIFT_WINDOW_SECS as u64 + 1));
        assert_eq!(late.gift_of, None, "too late for the gift");
        let mut tier3 = tier1(recipient(Platform::Twitch, "t3", "Tier3", None), 1);
        tier3.amount = Some(Amount::Subs {
            count: 1,
            tier: Some("Tier 3".into()),
        });
        assert_eq!(rec(&mut s, tier3).gift_of, None, "another tier");
        let yt = tier1(recipient(Platform::Youtube, "y", "Y", None), 1);
        assert_eq!(rec(&mut s, yt).gift_of, None, "another platform");
        let mut test = tier1(recipient(Platform::Twitch, "t", "T", None), 1);
        test.test = true;
        assert_eq!(rec(&mut s, test).gift_of, None, "tests only link to tests");
        // Alone, with no gift at all, it's a row of its own and still not counted.
        assert!(s.session().unwrap().recipients(g.id).is_empty());
        assert_eq!(s.session().unwrap().totals.counts.get(&Kind::Sub), None);
    }

    #[test]
    fn two_twitch_gifts_fill_in_order_and_early_recipients_join_their_gift() {
        let d = TempDir::new();
        let mut s = live(&d);
        // Twitch sometimes sends a recipient before its gift.
        let early = rec(
            &mut s,
            tier1(recipient(Platform::Twitch, "r0", "Early", None), 0),
        );
        assert_eq!(early.gift_of, None);
        let a = rec(&mut s, tier1(gift(Platform::Twitch, "a", user("A"), 2), 1));
        let b = rec(&mut s, tier1(gift(Platform::Twitch, "b", user("B"), 2), 2));
        let r: Vec<_> = (3..=5)
            .map(|i| {
                let e = recipient(Platform::Twitch, &format!("r{i}"), &format!("R{i}"), None);
                rec(&mut s, tier1(e, i))
            })
            .collect();
        assert_eq!(
            r.iter().map(|e| e.gift_of).collect::<Vec<_>>(),
            [Some(a.id), Some(b.id), Some(b.id)],
            "the oldest gift with room first"
        );
        let session = s.session().unwrap();
        assert_eq!(session.recipients(a.id), [early.id, r[0].id]);
        assert_eq!(session.recipients(b.id), [r[1].id, r[2].id]);
        assert_eq!(session.totals.gifts, 4);
        // The late link was written down: a restart keeps it.
        drop(s);
        let s = Store::open(&d.0).unwrap();
        let session = s.session().unwrap();
        assert_eq!(session.recipients(a.id), [early.id, r[0].id]);
        assert_eq!(session.recipients(b.id), [r[1].id, r[2].id]);
        assert_eq!(session.totals.gifts, 4);
        assert_eq!(session.totals.counts.get(&Kind::Sub), None);
    }

    #[test]
    fn a_youtube_recipient_links_to_its_named_gift_exactly() {
        let d = TempDir::new();
        let mut s = live(&d);
        let g = rec(&mut s, gift(Platform::Youtube, "M6", user("Gifter"), 2));
        let other = rec(&mut s, gift(Platform::Youtube, "M7", user("Other"), 2));
        // Far outside Twitch's window, and more than the count: exact links don't care.
        let r: Vec<_> = (1..=3)
            .map(|i| {
                let mut e = recipient(Platform::Youtube, &format!("r{i}"), "R", Some("M6"));
                e.at = at(600 * i);
                rec(&mut s, e)
            })
            .collect();
        assert!(r.iter().all(|e| e.gift_of == Some(g.id)));
        assert!(s.session().unwrap().recipients(other.id).is_empty());
        // Named but not here yet: linked when the gift comes, never to another gift.
        let early = rec(
            &mut s,
            recipient(Platform::Youtube, "r9", "Early", Some("M9")),
        );
        assert_eq!(early.gift_of, None);
        let unnamed = rec(&mut s, recipient(Platform::Youtube, "rx", "X", None));
        assert_eq!(unnamed.gift_of, None, "no timing guesses on YouTube");
        let late = rec(&mut s, gift(Platform::Youtube, "M9", user("Late"), 1));
        assert_eq!(s.session().unwrap().recipients(late.id), [early.id]);
        let t = &s.session().unwrap().totals;
        assert_eq!(t.gifts, 5);
        assert_eq!(t.counts.get(&Kind::Member), None);
        assert_eq!(t.session_counts()[2], (keys::SESSION_MEMBERS, 0));
    }

    #[test]
    fn removals_leave_links_alone() {
        let d = TempDir::new();
        let mut s = live(&d);
        let g = rec(
            &mut s,
            tier1(gift(Platform::Twitch, "g", user("Gifter"), 2), 0),
        );
        let r1 = rec(
            &mut s,
            tier1(recipient(Platform::Twitch, "r1", "R1", None), 1),
        );
        let r2 = rec(
            &mut s,
            tier1(recipient(Platform::Twitch, "r2", "R2", None), 2),
        );
        let gone = s.remove(&clear(Platform::Twitch, user("R1"))).unwrap();
        assert_eq!(gone.hidden, [r1.id], "only the recipient's own row");
        let gone = s.remove(&clear(Platform::Twitch, user("Gifter"))).unwrap();
        assert_eq!(gone.hidden, [g.id], "the gift goes; its recipients stay");
        let session = s.session().unwrap();
        let r2 = session.events.iter().find(|e| e.id == r2.id).unwrap();
        assert!(!r2.hidden);
        assert_eq!(r2.gift_of, Some(g.id), "a client shows it as its own row");
        assert_eq!(session.recipients(g.id), [r1.id, r2.id]);
        assert_eq!(session.totals.gifts, 2, "the money was real");
        assert!(session.leaderboard().is_empty());
    }

    #[test]
    fn only_subs_and_members_are_gifted_and_the_store_sets_the_link() {
        let mut e = recipient(Platform::External, "x", "X", Some("g1"));
        assert_eq!(e.validate(), Ok(()));
        e.kind = Kind::Cheer;
        assert!(e.validate().is_err());
        let mut e = recipient(Platform::External, "x", "X", Some("g1"));
        e.gifted = false;
        assert!(e.validate().is_err(), "a gift id needs gifted");
        let d = TempDir::new();
        let mut s = live(&d);
        let mut forged = recipient(Platform::Twitch, "f", "F", None);
        forged.gift_of = Some(99);
        assert_eq!(rec(&mut s, forged).gift_of, None);
        let json =
            serde_json::to_value(recipient(Platform::Youtube, "r", "R", Some("M6"))).unwrap();
        assert_eq!(json["gifted"], true);
        assert_eq!(json["gift_platform_id"], "M6");
        let plain = serde_json::to_value(cheer("c", 1)).unwrap();
        assert!(plain.get("gifted").is_none() && plain.get("gift_of").is_none());
    }

    #[test]
    fn times_parse_with_offsets_and_fractions() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339(&rfc3339(1_765_051_200)), Some(1_765_051_200));
        assert_eq!(
            parse_rfc3339("2026-12-06T09:00:01.123456789+00:00"),
            parse_rfc3339("2026-12-06T09:00:01Z")
        );
        assert_eq!(
            parse_rfc3339("2026-12-06T01:00:01-08:00"),
            parse_rfc3339("2026-12-06T09:00:01Z")
        );
        assert_eq!(parse_rfc3339("2024-02-29T00:00:00Z"), Some(1_709_164_800));
        assert_eq!(parse_rfc3339("not a time"), None);
        assert_eq!(parse_rfc3339("2026-12-06T09:00:01+0800"), None);
    }

    /// A YouTube Super Chat from the live chat (`id`) or the backfill (`superChatEvents:id`).
    fn super_chat(pid: &str, who: &str, usd: u64, at: &str) -> StreamEvent {
        StreamEvent {
            at: at.to_owned(),
            amount: Some(Amount::Money {
                micros: usd * 1_000_000,
                currency: "USD".into(),
            }),
            usd_cents: Some(usd * 100),
            ..ev(Platform::Youtube, Kind::SuperChat, pid, user(who))
        }
    }

    fn backfilled(id: &str, who: &str, usd: u64, at: &str) -> StreamEvent {
        super_chat(&format!("{BACKFILL_PREFIX}{id}"), who, usd, at)
    }

    fn new(s: &mut Store, e: StreamEvent) -> bool {
        matches!(s.record(e).unwrap(), Recorded::New(_))
    }

    fn super_chats(s: &Store) -> (u64, u64) {
        let t = &s.session().unwrap().totals;
        (
            t.counts.get(&Kind::SuperChat).copied().unwrap_or(0),
            t.usd_cents,
        )
    }

    #[test]
    fn a_super_chat_seen_only_in_the_backfill_is_added_once() {
        let d = TempDir::new();
        let mut s = live(&d);
        assert!(new(
            &mut s,
            backfilled("E1", "A", 5, "2026-12-07T20:00:00Z")
        ));
        // The next start reads the backfill again.
        assert!(!new(
            &mut s,
            backfilled("E1", "A", 5, "2026-12-07T20:00:00Z")
        ));
        assert_eq!(super_chats(&s), (1, 500));
        assert!(s.session().unwrap().events[0].is_backfilled());
        // And again after a restart.
        drop(s);
        let mut s = Store::open(&d.0).unwrap();
        assert!(!new(
            &mut s,
            backfilled("E1", "A", 5, "2026-12-07T20:00:00Z")
        ));
        assert_eq!(super_chats(&s), (1, 500));
    }

    #[test]
    fn a_super_chat_in_both_the_backfill_and_the_live_chat_counts_once() {
        let d = TempDir::new();
        let mut s = live(&d);
        // Live first (the backlog on start), then the backfill dated a second apart.
        assert!(new(
            &mut s,
            super_chat("L1", "A", 5, "2026-12-07T20:00:01+00:00")
        ));
        assert!(!new(
            &mut s,
            backfilled("E1", "A", 5, "2026-12-07T20:00:00Z")
        ));
        // Backfill first (the engine came up mid-purchase), then the live chat.
        assert!(new(
            &mut s,
            backfilled("E2", "B", 10, "2026-12-07T20:05:00Z")
        ));
        assert!(!new(
            &mut s,
            super_chat("L2", "B", 10, "2026-12-07T20:05:02Z")
        ));
        assert_eq!(super_chats(&s), (2, 1500));
        // Repeats of the dropped twins stay dropped.
        assert!(!new(
            &mut s,
            super_chat("L2", "B", 10, "2026-12-07T20:05:02Z")
        ));
        assert!(!new(
            &mut s,
            backfilled("E1", "A", 5, "2026-12-07T20:00:00Z")
        ));
        assert_eq!(super_chats(&s), (2, 1500));

        // After a restart nothing about the twins was written down, and they still match.
        drop(s);
        let mut s = Store::open(&d.0).unwrap();
        assert!(!new(
            &mut s,
            backfilled("E1", "A", 5, "2026-12-07T20:00:00Z")
        ));
        assert!(!new(
            &mut s,
            super_chat("L2", "B", 10, "2026-12-07T20:05:02Z")
        ));
        assert_eq!(super_chats(&s), (2, 1500));
        let ids: Vec<_> = s.session().unwrap().events.iter().map(|e| e.id).collect();
        assert_eq!(ids.len(), 2);
    }

    #[test]
    fn twins_match_one_to_one_and_only_when_everything_agrees() {
        let d = TempDir::new();
        let mut s = live(&d);
        // Two equal Super Chats a few seconds apart, both seen live; the backfill has both and
        // a third that the engine missed.
        assert!(new(
            &mut s,
            super_chat("L1", "A", 5, "2026-12-07T20:00:00Z")
        ));
        assert!(new(
            &mut s,
            super_chat("L2", "A", 5, "2026-12-07T20:00:05Z")
        ));
        assert!(!new(
            &mut s,
            backfilled("E1", "A", 5, "2026-12-07T20:00:00Z")
        ));
        assert!(!new(
            &mut s,
            backfilled("E2", "A", 5, "2026-12-07T20:00:05Z")
        ));
        assert!(new(
            &mut s,
            backfilled("E3", "A", 5, "2026-12-07T20:00:09Z")
        ));
        assert_eq!(super_chats(&s), (3, 1500));

        // A different viewer, amount, currency, kind or a time too far apart is its own.
        assert!(new(
            &mut s,
            super_chat("L4", "A", 7, "2026-12-07T21:00:00Z")
        ));
        assert!(new(
            &mut s,
            backfilled("E4", "B", 7, "2026-12-07T21:00:00Z")
        ));
        assert!(new(
            &mut s,
            backfilled("E5", "A", 8, "2026-12-07T21:00:00Z")
        ));
        let mut yen = backfilled("E6", "A", 7, "2026-12-07T21:00:00Z");
        yen.amount = Some(Amount::Money {
            micros: 7_000_000,
            currency: "JPY".into(),
        });
        yen.usd_cents = None;
        assert!(new(&mut s, yen));
        let mut sticker = backfilled("E7", "A", 7, "2026-12-07T21:00:00Z");
        sticker.kind = Kind::SuperSticker;
        assert!(new(&mut s, sticker));
        assert!(new(
            &mut s,
            backfilled("E8", "A", 7, "2026-12-07T21:01:01Z")
        ));
        // Two live ones never match each other, nor two backfilled ones.
        assert!(new(
            &mut s,
            super_chat("L9", "C", 3, "2026-12-07T22:00:00Z")
        ));
        assert!(new(
            &mut s,
            super_chat("L10", "C", 3, "2026-12-07T22:00:00Z")
        ));
        assert!(new(
            &mut s,
            backfilled("E9", "D", 3, "2026-12-07T22:00:00Z")
        ));
        assert!(new(
            &mut s,
            backfilled("E10", "D", 3, "2026-12-07T22:00:00Z")
        ));
        // Nothing without a channel id is matched.
        let mut nobody = backfilled("E11", "C", 3, "2026-12-07T22:00:00Z");
        nobody.user.id = None;
        assert!(new(&mut s, nobody));
    }

    #[test]
    fn test_super_chats_never_match_and_never_count() {
        let d = TempDir::new();
        let mut s = live(&d);
        let mut t = super_chat("T1", "A", 5, "2026-12-07T20:00:00Z");
        t.test = true;
        assert!(new(&mut s, t));
        // The real one isn't swallowed by the test event, and a test twin doesn't vanish.
        assert!(new(
            &mut s,
            backfilled("E1", "A", 5, "2026-12-07T20:00:00Z")
        ));
        let mut t2 = super_chat("T2", "A", 5, "2026-12-07T20:00:00Z");
        t2.test = true;
        assert!(new(&mut s, t2));
        assert_eq!(super_chats(&s), (1, 500), "only the real one counts");
        assert_eq!(s.session().unwrap().events.len(), 3);
    }

    #[test]
    fn a_backfilled_super_chat_from_before_the_session_is_an_earlier_streams() {
        let d = TempDir::new();
        let mut s = Store::open(&d.0).unwrap();
        // Opened 2026-12-07T20:00:00Z.
        s.open_session(1_796_673_600_000).unwrap();
        assert!(!new(
            &mut s,
            backfilled("OLD", "A", 5, "2026-12-07T19:59:59Z")
        ));
        assert!(new(
            &mut s,
            backfilled("NEW", "A", 5, "2026-12-07T20:00:00Z")
        ));
        // The live chat has no such bound: its backlog is this broadcast's.
        assert!(new(
            &mut s,
            super_chat("L1", "B", 5, "2026-12-07T19:59:00Z")
        ));
        assert_eq!(super_chats(&s), (2, 1000));
    }
}
