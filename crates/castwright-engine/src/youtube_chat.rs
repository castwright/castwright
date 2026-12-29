// SPDX-License-Identifier: AGPL-3.0-or-later
//! YouTube live chat events (castwright/castwright#219): Super Chats, Super Stickers, new
//! members, milestones and gifted memberships from the broadcast's live chat, recorded as
//! [`StreamEvent`]s. A moderator's ban or deleted message becomes a [`Removal`] (#256), the
//! same model Twitch's chat removals use (#259).
//!
//! Plain chat isn't recorded: the chat stream is a provider's (duplexchat's). But every chat
//! item, removal and the reader's state also goes to the chat feed (#529), `chat.youtube.*`
//! events for plugins granted `chat:feed:youtube`, so a provider can show YouTube chat as
//! it arrives instead of polling for it.
//!
//! The reader holds `liveChatMessages.streamList` open and reads each message as it's pushed.
//! YouTube closes each open after about 10 s and bills 5 units per open, however busy the
//! chat (measured in R19, #213), so the reader reopens with the last page token as soon as
//! YouTube closes, while the day's quota affords it (#539): the ledger spreads what's left
//! over the planned stream, stretching the cadence toward 60 s as it runs down. Chat sent
//! while no open is held waits for the next one. Never `liveChatMessages.list`: polling it
//! burns the day.
//!
//! The [`Ledger`] counts every YouTube call, the broadcast ones too, per Pacific day (when
//! YouTube resets the quota), against `[youtube] daily_quota` ([`Quota`]). At 70 % it warns; at 90 % the reader stops reopening, so going
//! live and ending a broadcast always have quota left.
//!
//! A poll's tally rides along (#443): each response's `activePollItem` (the open poll, with
//! counts for the channel owner) and a closed `pollEvent` item become [`PollUpdate`]s. Counts
//! move as often as the reader reopens, not per vote.
//!
//! When it starts, after the first open, it reads `superChatEvents.list` once (1 unit) for
//! Super Chats sent while the engine was down (#257). Those ids differ from the live chat's,
//! so the store matches the two copies by channel, amount and time and counts each once.
//!
//! The reader runs on a thread of its own and restarts itself after a panic. Nothing in it
//! touches program output: a failure costs the events, not the stream. Only the event fields
//! of the model are kept, and nothing from a payload or a token is logged.

use castwright_core::polls::{PollUpdate, Side};
use castwright_core::stream_events::{
    Amount, BACKFILL_PREFIX, Kind, MAX_MESSAGE, MAX_NAME, MAX_PLATFORM_ID, Platform, Removal,
    StreamEvent, User, parse_rfc3339,
};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// YouTube's default daily quota, and `[youtube] daily_quota`'s default.
pub const DAILY_QUOTA: u64 = 10_000;
/// How long a stream is planned to run unless `[youtube] planned_hours` says.
const PLANNED: Duration = Duration::from_secs(6 * 3600);
/// How many `videos.insert` calls YouTube takes a day. They have a limit of their own,
/// outside the units.
pub const DAILY_UPLOADS: u64 = 100;
/// What one `streamList` open costs.
pub const OPEN_COST: u64 = 5;
/// Warn from here (percent of the day's quota).
const WARN_AT: u64 = 70;
/// Stop reopening from here, keeping the rest for going live and ending.
const CUT_AT: u64 = 90;

/// What a Data API call costs, by method and path, from Google's table
/// (<https://developers.google.com/youtube/v3/determine_quota_cost>, read 2026-12-28). Lists
/// are 1 unit and a `streamList` open 5. A write to a broadcast or its stream (insert, bind,
/// transition, update) is 1, one to live chat (a poll opening or closing) 20, and
/// `videos.update` 50. A write not listed here counts as 50, so a new call can't be
/// undercounted by much without someone looking it up.
pub fn cost(method: &str, path: &str) -> u64 {
    match (method, path) {
        ("GET", p) if p.starts_with("liveChat/messages") => OPEN_COST,
        ("GET", _) => 1,
        (_, p) if p.starts_with("liveBroadcasts") || p.starts_with("liveStreams") => 1,
        (_, p) if p.starts_with("liveChat/messages") => 20,
        _ => 50,
    }
}

// ---------- quota ledger ----------

/// The config's `[youtube]` quota settings (#896): `daily_quota`, for a project Google has
/// given a different quota, and `planned_hours`, how long a stream the chat reader makes the
/// day last. Read when the engine starts.
#[derive(Debug, Clone, PartialEq)]
pub struct Quota {
    pub daily: u64,
    pub planned: Duration,
}

impl Default for Quota {
    fn default() -> Self {
        Self {
            daily: DAILY_QUOTA,
            planned: PLANNED,
        }
    }
}

impl Quota {
    /// From the config's extra tables. A value that makes no sense keeps its default and is
    /// named in the problems.
    pub fn from_extra(extra: &toml::Table) -> (Self, Vec<String>) {
        let mut q = Self::default();
        let mut problems = Vec::new();
        let field = |k: &str| extra.get("youtube").and_then(|t| t.get(k));
        if let Some(v) = field("daily_quota") {
            match v.as_integer() {
                Some(n) if (100..=1_000_000_000).contains(&n) => q.daily = n as u64,
                _ => problems.push(format!(
                    "`[youtube] daily_quota` must be a whole number of units, 100 or more, not {v}; using {DAILY_QUOTA}"
                )),
            }
        }
        if let Some(v) = field("planned_hours") {
            match v.as_float().or_else(|| v.as_integer().map(|n| n as f64)) {
                Some(h) if (1.0..=24.0).contains(&h) => {
                    q.planned = Duration::from_secs_f64(h * 3600.0)
                }
                _ => problems.push(format!(
                    "`[youtube] planned_hours` must be 1 to 24, not {v}; using {}",
                    PLANNED.as_secs() / 3600
                )),
            }
        }
        (q, problems)
    }
}

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
struct Day {
    /// The Pacific date, `2026-12-06`.
    day: String,
    units: u64,
    /// `videos.insert` calls, which YouTube counts apart from the units.
    #[serde(default)]
    uploads: u64,
}

/// Units spent today, per Pacific day, shared by every YouTube call in the engine. Kept on
/// disk so a restart mid-stream doesn't forget what's been spent.
#[derive(Debug)]
pub struct Ledger {
    budget: u64,
    planned: Duration,
    path: Option<PathBuf>,
    today: Mutex<Day>,
}

static SHARED: OnceLock<Arc<Ledger>> = OnceLock::new();

/// Make `l` the ledger every [`crate::youtube::Api`] counts into.
pub fn share_ledger(l: Arc<Ledger>) {
    let _ = SHARED.set(l);
}

/// The engine's ledger, once [`share_ledger`] has set it.
pub fn shared_ledger() -> Option<Arc<Ledger>> {
    SHARED.get().cloned()
}

impl Ledger {
    /// A ledger for a `budget`-unit day, kept at `path` if given (what's there is read back).
    pub fn open(path: Option<PathBuf>, budget: u64) -> Arc<Self> {
        Self::open_with(
            path,
            &Quota {
                daily: budget,
                ..Quota::default()
            },
        )
    }

    /// [`Self::open`] with the config's settings.
    pub fn open_with(path: Option<PathBuf>, quota: &Quota) -> Arc<Self> {
        let today = path
            .as_ref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Arc::new(Self {
            budget: quota.daily,
            planned: quota.planned,
            path,
            today: Mutex::new(today),
        })
    }

    /// Count `units` spent now.
    pub fn charge(&self, units: u64) {
        self.charge_at(units, now_secs());
    }

    fn charge_at(&self, units: u64, now: u64) {
        self.count_at(units, 0, now);
    }

    /// Count one upload started now.
    pub fn charge_upload(&self) {
        self.count_at(0, 1, now_secs());
    }

    /// Whether YouTube takes another upload today.
    pub fn upload_allowed(&self) -> bool {
        let mut t = self.today.lock().unwrap();
        roll(&mut t, now_secs());
        t.uploads < DAILY_UPLOADS
    }

    /// How long a stream the day's units are spread over.
    pub fn planned(&self) -> Duration {
        self.planned
    }

    fn count_at(&self, units: u64, uploads: u64, now: u64) {
        let snapshot = {
            let mut t = self.today.lock().unwrap();
            roll(&mut t, now);
            t.units += units;
            t.uploads += uploads;
            t.clone()
        };
        if let Some(p) = &self.path {
            // Best effort: a ledger that can't be saved still counts in memory.
            let tmp = p.with_extension("tmp");
            if let Ok(b) = serde_json::to_vec(&snapshot)
                && std::fs::write(&tmp, b).is_ok()
            {
                let _ = std::fs::rename(&tmp, p);
            }
        }
    }

    /// Units spent today.
    pub fn used(&self) -> u64 {
        self.used_at(now_secs())
    }

    fn used_at(&self, now: u64) -> u64 {
        let mut t = self.today.lock().unwrap();
        roll(&mut t, now);
        t.units
    }

    /// Units left of today's whole budget, the 10 % past the cut included: going live and
    /// ending a broadcast may use those.
    pub fn left(&self) -> u64 {
        self.budget.saturating_sub(self.used())
    }

    fn cut(&self) -> u64 {
        self.budget * CUT_AT / 100
    }

    /// Whether another `streamList` open stays under the 90 % cut.
    pub fn events_allowed(&self) -> bool {
        self.allows(OPEN_COST)
    }

    /// Whether spending `units` more stays under the 90 % cut.
    pub fn allows(&self, units: u64) -> bool {
        self.used() + units <= self.cut()
    }

    /// Past 70 % of the day.
    pub fn warning(&self) -> bool {
        self.used() * 100 >= self.budget * WARN_AT
    }

    /// How long to wait between opens so the opens left under the cut last `left`: never
    /// shorter than `min`, never longer than `max`.
    pub fn gap(&self, left: Duration, min: Duration, max: Duration) -> Duration {
        let opens = self.cut().saturating_sub(self.used()) / OPEN_COST;
        if opens == 0 {
            return max;
        }
        (left / opens.min(u32::MAX as u64) as u32).clamp(min, max)
    }

    pub fn status(&self) -> Value {
        let used = self.used();
        let day = self.today.lock().unwrap().day.clone();
        json!({
            "day": day,
            "used": used,
            "budget": self.budget,
            "warning": used * 100 >= self.budget * WARN_AT,
            "cut": used + OPEN_COST > self.cut(),
        })
    }
}

/// Start a new day's count once the Pacific date changes.
fn roll(t: &mut Day, now: u64) {
    let day = pacific_day(now);
    if t.day != day {
        *t = Day {
            day,
            ..Day::default()
        };
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Days since 1970-01-01 for a civil date (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The civil date of a day count.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if m <= 2 {
            yoe + era * 400 + 1
        } else {
            yoe + era * 400
        },
        m,
        d,
    )
}

/// The `n`th Sunday (1-based) of a month, as a day count.
fn nth_sunday(y: i64, m: i64, n: i64) -> i64 {
    let first = days_from_civil(y, m, 1);
    let weekday = (first + 4).rem_euclid(7); // 1970-01-01 was a Thursday; 0 = Sunday
    first + (7 - weekday) % 7 + 7 * (n - 1)
}

/// The date in US Pacific time (where YouTube's quota day turns over) at `secs` since the
/// epoch: UTC−7 from the second Sunday of March, 02:00, to the first Sunday of November, 02:00;
/// UTC−8 otherwise.
pub fn pacific_day(secs: u64) -> String {
    let secs = secs as i64;
    let (y, _, _) = civil_from_days((secs - 8 * 3600).div_euclid(86_400));
    let dst_from = nth_sunday(y, 3, 2) * 86_400 + 10 * 3600; // 02:00 PST
    let dst_to = nth_sunday(y, 11, 1) * 86_400 + 9 * 3600; // 02:00 PDT
    let offset = if (dst_from..dst_to).contains(&secs) {
        7
    } else {
        8
    };
    let (y, m, d) = civil_from_days((secs - offset * 3600).div_euclid(86_400));
    format!("{y:04}-{m:02}-{d:02}")
}

// ---------- the stream's framing ----------

/// Splits a stream of JSON (an array, or objects one after another) into its top-level
/// objects as the bytes arrive.
#[derive(Default)]
pub struct Splitter {
    /// The object being read, from its opening brace.
    buf: Vec<u8>,
    depth: u32,
    in_str: bool,
    esc: bool,
}

impl Splitter {
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Value> {
        let mut out = Vec::new();
        for &b in bytes {
            if self.depth == 0 {
                // Between objects: the array's brackets and commas.
                if b == b'{' {
                    self.buf.clear();
                    self.buf.push(b);
                    self.depth = 1;
                }
                continue;
            }
            self.buf.push(b);
            if self.in_str {
                match (self.esc, b) {
                    (true, _) => self.esc = false,
                    (false, b'\\') => self.esc = true,
                    (false, b'"') => self.in_str = false,
                    _ => {}
                }
                continue;
            }
            match b {
                b'"' => self.in_str = true,
                b'{' => self.depth += 1,
                b'}' => {
                    self.depth -= 1;
                    if self.depth == 0 {
                        if let Ok(v) = serde_json::from_slice(&self.buf) {
                            out.push(v);
                        }
                        self.buf.clear();
                    }
                }
                _ => {}
            }
        }
        out
    }
}

/// Why an open failed.
#[derive(Debug, Clone, PartialEq)]
pub enum OpenError {
    /// The chat is over (`liveChatEnded`, `liveChatNotFound`, `liveChatDisabled`).
    Ended,
    /// The access token expired: sign in again.
    Unauthorized,
    /// YouTube says the quota or rate is used up.
    Quota,
    /// Anything else: try again after a while.
    Other(String),
}

impl OpenError {
    pub fn from_status(status: u16, body: &Value) -> Self {
        let reason = body["error"]["errors"][0]["reason"].as_str().unwrap_or("");
        match (status, reason) {
            (401, _) => Self::Unauthorized,
            (_, "liveChatEnded" | "liveChatNotFound" | "liveChatDisabled") => Self::Ended,
            (_, "quotaExceeded" | "rateLimitExceeded" | "dailyLimitExceeded") => Self::Quota,
            _ => Self::Other(format!(
                "YouTube live chat: {}",
                body["error"]["message"]
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("HTTP {status}"))
            )),
        }
    }
}

// ---------- mapping ----------

fn clip(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// A live chat message as a stream event, if it's one of the paid or membership kinds.
/// Plain chat and removals give `None`. A gift is counted once, from the gifter's
/// `membershipGiftingEvent`; each recipient's `giftMembershipReceivedEvent` is a `gifted`
/// `member` naming that gift's message id, so the store links it exactly (#254).
pub fn to_event(item: &Value) -> Option<StreamEvent> {
    let s = &item["snippet"];
    let money = |d: &Value| {
        Some(Amount::Money {
            micros: d["amountMicros"].as_str()?.parse().ok()?,
            currency: d["currency"].as_str()?.to_ascii_uppercase(),
        })
    };
    let level = |d: &Value, key: &str| d[key].as_str().map(|l| clip(l, MAX_NAME));
    let text = |d: &Value| {
        d["userComment"]
            .as_str()
            .filter(|c| !c.is_empty())
            .map(|c| clip(c, MAX_MESSAGE))
    };
    let (kind, amount, message) = match s["type"].as_str()? {
        "superChatEvent" => {
            let d = &s["superChatDetails"];
            (Kind::SuperChat, Some(money(d)?), text(d))
        }
        "superStickerEvent" => (
            Kind::SuperSticker,
            Some(money(&s["superStickerDetails"])?),
            None,
        ),
        "newSponsorEvent" => {
            let d = &s["newSponsorDetails"];
            let tier = level(d, "memberLevelName");
            (Kind::Member, Some(Amount::Subs { count: 1, tier }), None)
        }
        "memberMilestoneChatEvent" => {
            let d = &s["memberMilestoneChatDetails"];
            let tier = level(d, "memberLevelName");
            (
                Kind::MemberMilestone,
                Some(Amount::Subs { count: 1, tier }),
                text(d),
            )
        }
        "membershipGiftingEvent" => {
            let d = &s["membershipGiftingDetails"];
            let count = d["giftMembershipsCount"]
                .as_u64()?
                .clamp(1, u32::MAX as u64) as u32;
            let tier = level(d, "giftMembershipsLevelName");
            (Kind::MemberGift, Some(Amount::Subs { count, tier }), None)
        }
        "giftMembershipReceivedEvent" => {
            let d = &s["giftMembershipReceivedDetails"];
            let tier = level(d, "memberLevelName");
            (Kind::Member, Some(Amount::Subs { count: 1, tier }), None)
        }
        _ => return None,
    };
    let gifted = s["type"] == "giftMembershipReceivedEvent";
    let gift_platform_id =
        s["giftMembershipReceivedDetails"]["associatedMembershipGiftingMessageId"]
            .as_str()
            .filter(|g| gifted && !g.is_empty() && g.chars().count() <= MAX_PLATFORM_ID)
            .map(str::to_owned);
    let usd_cents = match &amount {
        Some(Amount::Money { micros, currency }) if currency == "USD" => Some(micros / 10_000),
        _ => None,
    };
    let a = &item["authorDetails"];
    let id = item["id"].as_str()?;
    if id.is_empty() || id.chars().count() > MAX_PLATFORM_ID {
        return None;
    }
    let e = StreamEvent {
        id: 0,
        platform_id: Some(id.to_string()),
        at: s["publishedAt"].as_str()?.to_string(),
        platform: Platform::Youtube,
        kind,
        user: User {
            id: a["channelId"]
                .as_str()
                .or(s["authorChannelId"].as_str())
                .map(|c| clip(c, MAX_NAME)),
            login: None,
            display: clip(a["displayName"].as_str().unwrap_or_default(), MAX_NAME),
            anonymous: false,
        },
        amount,
        usd_cents,
        message,
        gifter_total: None,
        gifted,
        gift_platform_id,
        gift_of: None,
        reward: None,
        test: false,
        ack: false,
        hidden: false,
        message_removed: false,
        refund: false,
    };
    e.validate().ok()?;
    Some(e)
}

/// A moderator's removal as a [`Removal`] (#256), else `None`:
/// - `userBannedEvent` (a ban or a timeout) clears the banned channel: all of its events this
///   stream leave the overlays, like Twitch's `clear_user_messages`.
/// - `tombstone` stands in for a deleted message under its original id, so the event with
///   that id is hidden whole. A deleted Super Chat or milestone *is* that chat item.
///
/// YouTube also simply leaves removed paid and membership messages out of later responses
/// (R19, #213); there's nothing to read there, and what was already recorded stays.
pub fn to_removal(item: &Value) -> Option<Removal> {
    let s = &item["snippet"];
    match s["type"].as_str()? {
        "userBannedEvent" => {
            let b = &s["userBannedDetails"]["bannedUserDetails"];
            let id = b["channelId"].as_str().filter(|c| !c.is_empty())?;
            Some(Removal {
                platform: Platform::Youtube,
                user: User {
                    id: Some(clip(id, MAX_NAME)),
                    login: None,
                    display: clip(b["displayName"].as_str().unwrap_or_default(), MAX_NAME),
                    anonymous: false,
                },
                message_id: None,
                event_id: None,
            })
        }
        "tombstone" => {
            let id = item["id"].as_str()?;
            if id.is_empty() || id.chars().count() > MAX_PLATFORM_ID {
                return None;
            }
            Some(Removal {
                platform: Platform::Youtube,
                user: User::default(),
                message_id: None,
                event_id: Some(id.to_string()),
            })
        }
        _ => None,
    }
}

/// A `superChatEvents.list` item as a stream event (#257): a Super Chat or Super Sticker read
/// back after the engine was down. Its `platform_id` is the item's id under
/// [`BACKFILL_PREFIX`], since it differs from the live chat item's; the store matches the two
/// by channel, amount and time. Shaped like [`to_event`]'s: no avatars or channel URLs, and a
/// sticker carries no text.
pub fn to_backfill_event(item: &Value) -> Option<StreamEvent> {
    let s = &item["snippet"];
    let sticker = s["isSuperStickerEvent"].as_bool().unwrap_or(false);
    let micros: u64 = match &s["amountMicros"] {
        Value::String(m) => m.parse().ok()?,
        m => m.as_u64()?,
    };
    let currency = s["currency"].as_str()?.to_ascii_uppercase();
    let usd_cents = (currency == "USD").then_some(micros / 10_000);
    let id = item["id"].as_str().filter(|i| !i.is_empty())?;
    let platform_id = format!("{BACKFILL_PREFIX}{id}");
    if platform_id.chars().count() > MAX_PLATFORM_ID {
        return None;
    }
    let who = &s["supporterDetails"];
    let e = StreamEvent {
        id: 0,
        platform_id: Some(platform_id),
        at: s["createdAt"].as_str()?.to_string(),
        platform: Platform::Youtube,
        kind: if sticker {
            Kind::SuperSticker
        } else {
            Kind::SuperChat
        },
        user: User {
            id: who["channelId"].as_str().map(|c| clip(c, MAX_NAME)),
            login: None,
            display: clip(who["displayName"].as_str().unwrap_or_default(), MAX_NAME),
            anonymous: false,
        },
        amount: Some(Amount::Money { micros, currency }),
        usd_cents,
        message: s["commentText"]
            .as_str()
            .filter(|c| !sticker && !c.is_empty())
            .map(|c| clip(c, MAX_MESSAGE)),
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
    };
    e.validate().ok()?;
    Some(e)
}

/// A `pollEvent` message as the poll's counts (#443): its id, each option's `tally` in order
/// (a string, per YouTube; `0` where it's missing), and whether it's closed. `None` for
/// anything else.
pub fn to_poll(item: &Value) -> Option<PollUpdate> {
    let s = &item["snippet"];
    if s["type"] != "pollEvent" {
        return None;
    }
    let id = item["id"].as_str().filter(|i| !i.is_empty())?;
    let d = &s["pollDetails"];
    let counts = d["metadata"]["options"]
        .as_array()?
        .iter()
        .map(|o| {
            o["tally"]
                .as_str()
                .and_then(|t| t.parse().ok())
                .or_else(|| o["tally"].as_u64())
                .unwrap_or(0)
        })
        .collect();
    Some(PollUpdate {
        platform: Side::Youtube,
        platform_id: clip(id, MAX_PLATFORM_ID),
        counts,
        closed: d["status"] == "closed",
    })
}

/// What kind of message an item is, for the log: no names, no text.
fn item_type(item: &Value) -> &str {
    item["snippet"]["type"].as_str().unwrap_or("?")
}

// ---------- the chat feed (#529) ----------

/// One chat message for plugins holding `chat:feed:youtube`.
pub const FEED_MESSAGE: &str = "chat.youtube.message";
/// One message is gone (a `tombstone`).
pub const FEED_DELETE: &str = "chat.youtube.delete";
/// Everything from one user is gone (a ban or a timeout).
pub const FEED_DELETE_USER: &str = "chat.youtube.delete-user";
/// The feed's state, after every open and when it stops.
pub const FEED_STATE: &str = "chat.youtube.feed";

/// Text in a feed message, at most: the plugin API's chat limit (`docs/plugin-api.md` §8).
const FEED_TEXT_BYTES: usize = 2048;

/// Where the chat feed goes: an event name ([`FEED_MESSAGE`] and the rest) and its data.
pub type FeedSink = Arc<dyn Fn(&'static str, Value) + Send + Sync>;

/// `s` cut to at most `max` bytes, on a character boundary.
fn clip_bytes(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// A chat item as the feed's message, in the plugin API's `ChatMessage` shape plus YouTube's
/// own `type`, the `video` it's on, and for paid and membership items their `amount`, `tier`
/// and YouTube's one-line `system` text. `None` for removals, polls and the kinds no chat
/// shows (mode changes, the chat ending). The text is the platform's own: custom emoji come
/// as their `:shortcode:`, which is all the Data API gives.
pub fn to_feed_message(item: &Value, video: &str) -> Option<Value> {
    let s = &item["snippet"];
    let kind = s["type"].as_str()?;
    let details = match kind {
        "textMessageEvent" => "textMessageDetails",
        "superChatEvent" => "superChatDetails",
        "superStickerEvent" => "superStickerDetails",
        "newSponsorEvent" => "newSponsorDetails",
        "memberMilestoneChatEvent" => "memberMilestoneChatDetails",
        "membershipGiftingEvent" => "membershipGiftingDetails",
        "giftMembershipReceivedEvent" => "giftMembershipReceivedDetails",
        _ => return None,
    };
    let d = &s[details];
    let id = item["id"].as_str().filter(|i| !i.is_empty())?;
    if id.chars().count() > MAX_PLATFORM_ID {
        return None;
    }
    let at = s["publishedAt"].as_str()?;
    parse_rfc3339(at)?;
    let a = &item["authorDetails"];
    let user_id = a["channelId"]
        .as_str()
        .or(s["authorChannelId"].as_str())
        .filter(|c| !c.is_empty())?;
    let display = a["displayName"].as_str().filter(|n| !n.is_empty())?;
    let roles: Vec<&str> = [
        ("isChatOwner", "broadcaster"),
        ("isChatModerator", "moderator"),
        ("isChatSponsor", "member"),
        ("isVerified", "verified"),
    ]
    .into_iter()
    .filter(|(k, _)| a[*k] == true)
    .map(|(_, r)| r)
    .collect();
    let mut user = json!({"id": clip(user_id, MAX_NAME), "display": clip(display, MAX_NAME),
                          "roles": roles});
    if let Some(p) = a["profileImageUrl"]
        .as_str()
        .filter(|p| p.starts_with("https://") && p.len() <= 500)
    {
        user["avatar"] = p.into();
    }
    let text = match kind {
        "textMessageEvent" => d["messageText"].as_str(),
        _ => d["userComment"].as_str(),
    }
    .or(s["textMessageDetails"]["messageText"].as_str())
    .map(|t| clip_bytes(t, FEED_TEXT_BYTES))
    .filter(|t| !t.is_empty());
    if kind == "textMessageEvent" && text.is_none() {
        return None;
    }
    let parts: Vec<Value> = text
        .map(|t| json!({"type": "text", "text": t}))
        .into_iter()
        .collect();
    let mut m = json!({
        "id": id,
        "at": at,
        "platform": "youtube",
        "video": clip(video, MAX_NAME),
        "user": user,
        "parts": parts,
        "kind": if kind == "textMessageEvent" { "chat" } else { "highlight" },
        "type": kind,
    });
    if let Some(amount) = d["amountDisplayString"].as_str().filter(|a| !a.is_empty()) {
        m["amount"] = clip(amount, MAX_NAME).into();
    }
    if let Some(tier) = d["tier"].as_u64() {
        m["tier"] = tier.into();
    }
    if kind != "textMessageEvent"
        && let Some(line) = s["displayMessage"].as_str().filter(|l| !l.is_empty())
    {
        m["system"] = clip_bytes(line, FEED_TEXT_BYTES).into();
    }
    Some(m)
}

/// A removal as the feed's event: a `tombstone` is [`FEED_DELETE`] of that message, a
/// `userBannedEvent` [`FEED_DELETE_USER`] of the banned channel. The same shapes as the chat
/// stream's `chat.delete` and `chat.delete-user`.
pub fn to_feed_removal(item: &Value) -> Option<(&'static str, Value)> {
    let r = to_removal(item)?;
    match (r.event_id, r.user.id) {
        (Some(id), _) => Some((FEED_DELETE, json!({"platform": "youtube", "id": id}))),
        (None, Some(user)) => Some((
            FEED_DELETE_USER,
            json!({"platform": "youtube", "user": {"id": user}}),
        )),
        _ => None,
    }
}

/// How long past an open's planned start the next state should arrive by: the longest an
/// open can last (the stream agent's 60 s) plus a margin.
const FEED_SLACK: Duration = Duration::from_secs(70);

/// The feed's state as [`FEED_STATE`]'s data: `reading` (another open is coming), `paused`
/// (quota), `error` (it's retrying), `ended` or `stopped`. `expect_s`: the next state arrives
/// within that many seconds, or the feed is gone; `0` once it has stopped.
fn feed_state(state: &str, video: &str, next: Option<Duration>) -> Value {
    let expect = next.map_or(0, |n| (n + FEED_SLACK).as_secs());
    json!({"state": state, "video": video, "expect_s": expect})
}

impl Shared {
    /// [`feed_state`] with the channel the video is on, when the reader knows it (#555).
    fn feed_state(&self, state: &str, video: &str, next: Option<Duration>) -> Value {
        let mut v = feed_state(state, video, next);
        if let Some(c) = &self.channel {
            v["channel"] = json!({"id": clip(&c.id, MAX_NAME), "title": clip(&c.title, MAX_NAME)});
        }
        v
    }
}

// ---------- the reader ----------

/// Where events go: `Ok(true)` for a new one, `Ok(false)` for one already recorded.
pub type Sink = Arc<dyn Fn(StreamEvent) -> Result<bool, String> + Send + Sync>;
/// Where removals go. They're never retried: a page read again sends them again, and the
/// store says a repeat changed nothing.
pub type RemovalSink = Arc<dyn Fn(Removal) -> Result<(), String> + Send + Sync>;
/// Where a poll's counts go (#443).
pub type PollSink = Arc<dyn Fn(PollUpdate) + Send + Sync>;
/// Signs in (again, after a token expires).
pub type Connect = Arc<dyn Fn() -> Result<Arc<crate::youtube::Api>, String> + Send + Sync>;

/// How often to reopen.
#[derive(Debug, Clone)]
pub struct Cadence {
    /// The shortest time from one open to the next (default none: reopen as soon as YouTube
    /// closes, paced only by the quota ledger; #539).
    pub min: Duration,
    /// The longest (60 s).
    pub max: Duration,
    /// How long the stream is planned to run, to spread the quota over (6 h, or the
    /// ledger's [`Ledger::planned`]).
    pub planned: Duration,
    /// After a failed open: the first wait, doubling up to `max`.
    pub retry: Duration,
    /// How long after the reader starts an open answering "the chat is over" is taken as
    /// "not up yet" and retried (2 min): right after go-live YouTube can still say
    /// `liveChatNotFound`/`liveChatEnded` (#624).
    pub grace: Duration,
}

impl Default for Cadence {
    fn default() -> Self {
        Self {
            min: Duration::ZERO,
            max: Duration::from_secs(60),
            planned: PLANNED,
            retry: Duration::from_secs(5),
            grace: Duration::from_secs(120),
        }
    }
}

impl Cadence {
    /// The default cadence with a floor of `min` between opens, to spend less quota at the
    /// cost of latency.
    pub fn with_min(min: Duration) -> Self {
        let d = Self::default();
        Self {
            min: min.min(d.max),
            ..d
        }
    }
}

/// What `/live` shows of the reader.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Status {
    /// `connecting`, `reading`, `paused` (quota), `ended`, `stopped` or `error`.
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub opens: u64,
    /// New events recorded: paid and membership items only, never plain chat.
    pub events: u64,
    /// Every chat item YouTube sent, plain chat included (#555): what tells a quiet chat from a
    /// reader that hears nothing.
    pub messages: u64,
    /// Bans and deleted messages passed on as removals (#256).
    pub removals: u64,
    /// Super Chats the backfill on start added (#257): ones the live chat didn't have.
    pub backfilled: u64,
    pub gap_s: u64,
    pub restarts: u32,
}

struct Shared {
    /// The broadcast whose chat this is.
    broadcast: String,
    status: Mutex<Status>,
    stop: AtomicBool,
    /// The last page token: kept across restarts so nothing is counted twice.
    page: Mutex<Option<String>>,
    /// Bumps on each new YouTube sign-in (#272): sign in again at once.
    sign_ins: Option<SignIns>,
    removals: Option<RemovalSink>,
    /// Read `superChatEvents.list` once, after the first open (#257).
    backfill: bool,
    /// Poll tallies (#443).
    polls: Option<PollSink>,
    /// The live chat's id, once found: what a poll is opened in.
    chat: Mutex<Option<String>>,
    /// Whether it was tried: once per reader, a restart after a panic included.
    backfill_tried: AtomicBool,
    /// The chat feed for plugins (#529).
    feed: Option<FeedSink>,
    /// The channel the broadcast is on, for the feed (#555).
    channel: Option<crate::youtube_session::Channel>,
    /// Read the broadcast's live chat id again before the next open (#555).
    recheck: Option<Arc<AtomicBool>>,
}

impl Shared {
    /// Tell the feed, if there is one.
    fn feed(&self, event: &'static str, data: Value) {
        if let Some(f) = &self.feed {
            f(event, data);
        }
    }

    /// Once stopped, a reader whose chat had ended says `stopped` too, so the feed's last word
    /// on the broadcast is that the engine let go of it. Once: the state becomes `stopped`.
    fn stopped_after_end(&self) {
        let mut st = self.status.lock().unwrap();
        if st.state == "ended" {
            st.state = "stopped";
            self.feed(
                FEED_STATE,
                self.feed_state("stopped", &self.broadcast, None),
            );
        }
    }
}

/// What a [`Reader`] takes besides its events sink.
#[derive(Default, Clone)]
pub struct Options {
    /// Sign in again as soon as this bumps (#272).
    pub sign_ins: Option<SignIns>,
    /// Bans and deleted messages (#256); without one they're skipped.
    pub removals: Option<RemovalSink>,
    /// After the first open, read `superChatEvents.list` once (1 unit) for Super Chats sent
    /// while the engine was down (#257). The events sink must be the store, which matches
    /// them to the live chat's copies.
    pub backfill: bool,
    /// Poll tallies from `activePollItem` and closed `pollEvent`s (#443); without one
    /// they're skipped.
    pub polls: Option<PollSink>,
    /// The chat feed for plugins (#529): every chat message, removal and the reader's state,
    /// as `chat.youtube.*` events; without one there's no feed.
    pub feed: Option<FeedSink>,
    /// The channel the broadcast is on, sent with the feed's state (#555).
    pub channel: Option<crate::youtube_session::Channel>,
    /// Set it to have the reader read the broadcast's live chat id again before its next open,
    /// and switch to it if YouTube changed it: the engine sets it once the broadcast goes live,
    /// in case a monitor-stream broadcast's chat isn't the same in `testing` and `live` (#555).
    pub recheck: Option<Arc<AtomicBool>>,
}

/// Bumps on each new YouTube sign-in ([`crate::stream_info::Platforms::youtube_sign_ins`]).
pub type SignIns = tokio::sync::watch::Receiver<u64>;

/// How a [`nap`] ended.
#[derive(Debug, PartialEq)]
pub(crate) enum Nap {
    Slept,
    Stopped,
    /// A new sign-in came in: sign in again now.
    SignedIn,
}

/// Whether `sign_ins` has bumped since last asked.
pub(crate) fn signed_in(sign_ins: &mut Option<SignIns>) -> bool {
    match sign_ins {
        Some(r) if r.has_changed().unwrap_or(false) => {
            r.borrow_and_update();
            true
        }
        _ => false,
    }
}

/// [`sleep`] that also wakes on a new sign-in.
pub(crate) fn nap(d: Duration, stop: &AtomicBool, sign_ins: &mut Option<SignIns>) -> Nap {
    let until = Instant::now() + d;
    loop {
        if stop.load(Ordering::SeqCst) {
            return Nap::Stopped;
        }
        if signed_in(sign_ins) {
            return Nap::SignedIn;
        }
        let now = Instant::now();
        if now >= until {
            return Nap::Slept;
        }
        std::thread::sleep((until - now).min(Duration::from_millis(50)));
    }
}

/// A running reader. Stops when dropped or [`Reader::stop`]ped.
pub struct Reader {
    shared: Arc<Shared>,
    ledger: Arc<Ledger>,
}

impl Reader {
    /// Start reading broadcast `broadcast`'s live chat on a thread of its own.
    pub fn spawn(
        broadcast: String,
        connect: Connect,
        ledger: Arc<Ledger>,
        sink: Sink,
        cadence: Cadence,
    ) -> Self {
        Self::spawn_with_sign_ins(broadcast, connect, ledger, sink, cadence, None)
    }

    /// [`Self::spawn`], signing in again as soon as `sign_ins` bumps.
    pub fn spawn_with_sign_ins(
        broadcast: String,
        connect: Connect,
        ledger: Arc<Ledger>,
        sink: Sink,
        cadence: Cadence,
        sign_ins: Option<SignIns>,
    ) -> Self {
        let options = Options {
            sign_ins,
            ..Options::default()
        };
        Self::spawn_with(broadcast, connect, ledger, sink, cadence, options)
    }

    /// [`Self::spawn`] with [`Options`].
    pub fn spawn_with(
        broadcast: String,
        connect: Connect,
        ledger: Arc<Ledger>,
        sink: Sink,
        cadence: Cadence,
        options: Options,
    ) -> Self {
        let shared = Arc::new(Shared {
            broadcast: broadcast.clone(),
            status: Mutex::new(Status {
                state: "connecting",
                ..Default::default()
            }),
            stop: AtomicBool::new(false),
            page: Mutex::new(None),
            sign_ins: options.sign_ins,
            removals: options.removals,
            backfill: options.backfill,
            backfill_tried: AtomicBool::new(false),
            polls: options.polls,
            chat: Mutex::new(None),
            feed: options.feed,
            channel: options.channel,
            recheck: options.recheck,
        });
        let (s, l) = (shared.clone(), ledger.clone());
        std::thread::Builder::new()
            .name("youtube-chat".into())
            .spawn(move || supervise(&broadcast, &connect, &l, &sink, &cadence, &s))
            .expect("spawn the YouTube live chat reader");
        Self { shared, ledger }
    }

    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        self.shared.stopped_after_end();
    }

    /// The live chat's id, once the reader has found it: where a poll goes (#443). `None`
    /// before, and once the chat has ended.
    pub fn live_chat_id(&self) -> Option<String> {
        let st = self.shared.status.lock().unwrap().state;
        if matches!(st, "ended" | "stopped") {
            return None;
        }
        self.shared.chat.lock().unwrap().clone()
    }

    pub fn status(&self) -> Value {
        let mut v = serde_json::to_value(&*self.shared.status.lock().unwrap()).unwrap_or_default();
        v["quota"] = self.ledger.status();
        v
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.stop();
    }
}

/// How a run ended.
#[derive(Debug, PartialEq)]
enum Exit {
    Stopped,
    Ended,
}

/// Run the reader, restarting it after a panic (with a growing wait), until it's stopped or
/// the chat ends.
fn supervise(
    broadcast: &str,
    connect: &Connect,
    ledger: &Arc<Ledger>,
    sink: &Sink,
    cadence: &Cadence,
    shared: &Arc<Shared>,
) {
    let mut wait = cadence.retry;
    loop {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(broadcast, connect, ledger, sink, cadence, shared)
        }));
        let set = |state, error: Option<String>| {
            let mut st = shared.status.lock().unwrap();
            st.state = state;
            st.error = error;
            let next = (state == "error").then_some(wait);
            shared.feed(FEED_STATE, shared.feed_state(state, broadcast, next));
        };
        match r {
            Ok(Exit::Stopped) => return set("stopped", None),
            Ok(Exit::Ended) => {
                tracing::info!("youtube live chat ended");
                set("ended", None);
                // Stopped while it ended: stop() may have looked before `ended` was set.
                if shared.stop.load(Ordering::SeqCst) {
                    shared.stopped_after_end();
                }
                return;
            }
            Err(_) => {
                tracing::warn!("youtube live chat reader crashed; restarting");
                set("error", Some("the reader crashed; restarting".into()));
                shared.status.lock().unwrap().restarts += 1;
                if !sleep(wait, &shared.stop) {
                    return set("stopped", None);
                }
                wait = (wait * 2).min(cadence.max);
            }
        }
    }
}

/// Sleep `d`, waking early (`false`) if stopped.
pub(crate) fn sleep(d: Duration, stop: &AtomicBool) -> bool {
    let until = Instant::now() + d;
    loop {
        if stop.load(Ordering::SeqCst) {
            return false;
        }
        let now = Instant::now();
        if now >= until {
            return true;
        }
        std::thread::sleep((until - now).min(Duration::from_millis(50)));
    }
}

fn run(
    broadcast: &str,
    connect: &Connect,
    ledger: &Ledger,
    sink: &Sink,
    cadence: &Cadence,
    shared: &Shared,
) -> Exit {
    let stop = &shared.stop;
    let set = |state: &'static str, error: Option<String>| {
        let mut st = shared.status.lock().unwrap();
        st.state = state;
        st.error = error;
    };
    let started = Instant::now();
    let mut failures = 0u32;
    let mut warned = false;
    let backoff = |failures: u32| {
        (cadence.retry * 2u32.saturating_pow(failures.saturating_sub(1).min(16))).min(cadence.max)
    };
    let mut sign_ins = shared.sign_ins.clone();

    // Sign in and find the chat. The sign-in is kept across tries: only a new one, or a
    // refusal, signs in again (#555).
    let mut signed: Option<Arc<crate::youtube::Api>> = None;
    let (mut api, mut chat) = loop {
        if stop.load(Ordering::SeqCst) {
            return Exit::Stopped;
        }
        let api = match signed.take() {
            Some(a) => Ok(a),
            None => connect(),
        };
        let found = api.and_then(|api| match api.live_chat_id(broadcast) {
            Ok(Some(chat)) => Ok((api, chat)),
            Ok(None) => {
                signed = Some(api);
                Err("the broadcast has no live chat (yet)".into())
            }
            Err(e) => {
                if !crate::stream_info::expired(&e) {
                    signed = Some(api);
                }
                Err(e)
            }
        });
        match found {
            Ok(f) => break f,
            Err(e) => {
                failures += 1;
                tracing::warn!("youtube live chat: {e}");
                set("error", Some(e));
                match nap(backoff(failures), stop, &mut sign_ins) {
                    Nap::Stopped => return Exit::Stopped,
                    Nap::SignedIn => {
                        tracing::info!("new YouTube sign-in; looking for the live chat again");
                        signed = None;
                        failures = 0;
                    }
                    Nap::Slept => {}
                }
            }
        }
    };
    failures = 0;
    let mut renew = false;
    tracing::debug!(broadcast, live_chat = %chat, "youtube live chat found");
    *shared.chat.lock().unwrap() = Some(chat.clone());

    loop {
        if stop.load(Ordering::SeqCst) {
            return Exit::Stopped;
        }
        // A new sign-in: read on with it.
        if std::mem::take(&mut renew) || signed_in(&mut sign_ins) {
            match connect() {
                Ok(a) => {
                    tracing::info!("new YouTube sign-in; reading the live chat with it");
                    api = a;
                    failures = 0;
                }
                Err(e) => {
                    failures += 1;
                    tracing::warn!("youtube live chat: {e}");
                    set("error", Some(e));
                }
            }
        }
        // Gone live: the chat id may not be the one read before (#555).
        if shared
            .recheck
            .as_ref()
            .is_some_and(|r| r.swap(false, Ordering::SeqCst))
        {
            match api.live_chat_id(broadcast) {
                Ok(Some(now)) if now != chat => {
                    tracing::info!(broadcast, was = %chat, now = %now, "youtube live chat: the broadcast's live chat changed when it went live; reading the new one");
                    chat = now;
                    *shared.page.lock().unwrap() = None;
                    *shared.chat.lock().unwrap() = Some(chat.clone());
                }
                Ok(_) => {
                    tracing::debug!(broadcast, live_chat = %chat, "youtube live chat: the same live chat now the broadcast is live")
                }
                Err(e) => tracing::warn!("youtube live chat: couldn't check the live chat id: {e}"),
            }
        }
        if !ledger.events_allowed() {
            set(
                "paused",
                Some("90 % of today's YouTube quota is used; events wait for tomorrow".into()),
            );
            shared.feed(
                FEED_STATE,
                shared.feed_state("paused", broadcast, Some(cadence.max)),
            );
            if !sleep(cadence.max, stop) {
                return Exit::Stopped;
            }
            continue;
        }
        let opened = Instant::now();
        let page = shared.page.lock().unwrap().clone();
        let mut ended = false;
        let (mut new, mut seen, mut removals) = (0u64, 0u64, 0u64);
        let r = api.stream_chat(&chat, page.as_deref(), &mut |response| {
            if let Some(polls) = &shared.polls
                && let Some(u) = to_poll(&response["activePollItem"])
            {
                polls(u);
            }
            for item in response["items"].as_array().into_iter().flatten() {
                seen += 1;
                if let Some(u) = to_poll(item) {
                    if let Some(polls) = &shared.polls {
                        polls(u);
                    }
                    continue;
                }
                // In order: a ban or tombstone after an event in the same page takes it away.
                if let Some((event, data)) = to_feed_removal(item) {
                    shared.feed(event, data);
                }
                if let Some(r) = to_removal(item) {
                    let Some(remove) = &shared.removals else {
                        continue;
                    };
                    match remove(r) {
                        Ok(()) => removals += 1,
                        Err(err) => {
                            let kind = item_type(item);
                            tracing::warn!(kind, "youtube live chat: removal not applied: {err}");
                        }
                    }
                    continue;
                }
                if shared.feed.is_some()
                    && let Some(m) = to_feed_message(item, broadcast)
                {
                    shared.feed(FEED_MESSAGE, m);
                }
                let Some(e) = to_event(item) else { continue };
                let kind = item_type(item).to_string();
                match sink(e) {
                    Ok(true) => new += 1,
                    Ok(false) => {}
                    Err(err) => tracing::warn!(kind, "youtube live chat: not recorded: {err}"),
                }
            }
            // After the items, so a cut mid-response re-reads them (and the store drops them).
            if let Some(p) = response["nextPageToken"].as_str() {
                *shared.page.lock().unwrap() = Some(p.to_string());
            }
            if response.get("offlineAt").is_some_and(|o| !o.is_null()) {
                ended = true;
            }
        });
        {
            let mut st = shared.status.lock().unwrap();
            st.opens += 1;
            st.events += new;
            st.messages += seen;
            st.removals += removals;
        }
        tracing::debug!(
            live_chat = %chat,
            messages = seen,
            new,
            ok = r.is_ok(),
            took_ms = opened.elapsed().as_millis() as u64,
            "youtube live chat open"
        );
        if new > 0 {
            tracing::info!(new, messages = seen, "youtube live chat events");
        }
        match r {
            Ok(()) if ended => return Exit::Ended,
            Ok(()) => {
                failures = 0;
                set("reading", None);
                // After the first open's backlog, so Super Chats it had keep their chat ids.
                if shared.backfill && !shared.backfill_tried.swap(true, Ordering::SeqCst) {
                    backfill(&api, ledger, sink, shared);
                }
            }
            // Right after go-live the chat may not be up yet: retry, don't stop (#624).
            Err(OpenError::Ended) if started.elapsed() < cadence.grace => {
                failures += 1;
                let e = "YouTube says the live chat isn't live (yet); retrying".to_string();
                tracing::info!("youtube live chat: {e}");
                set("error", Some(e));
            }
            Err(OpenError::Ended) => return Exit::Ended,
            Err(OpenError::Unauthorized) => match connect() {
                Ok(a) => {
                    api = a;
                    continue;
                }
                Err(e) => {
                    failures += 1;
                    set("error", Some(e));
                }
            },
            Err(OpenError::Quota) => {
                set("paused", Some("YouTube says the quota is used up".into()));
                shared.feed(
                    FEED_STATE,
                    shared.feed_state("paused", broadcast, Some(cadence.max * 5)),
                );
                match nap(cadence.max * 5, stop, &mut sign_ins) {
                    Nap::Stopped => return Exit::Stopped,
                    Nap::SignedIn => renew = true,
                    Nap::Slept => {}
                }
                continue;
            }
            Err(OpenError::Other(e)) => {
                failures += 1;
                tracing::warn!("{e}");
                set("error", Some(e));
            }
        }
        if ledger.warning() && !std::mem::replace(&mut warned, true) {
            tracing::warn!(
                used = ledger.used(),
                "youtube: over 70 % of today's quota is used"
            );
        }
        let gap = if failures > 0 {
            backoff(failures)
        } else {
            let left = cadence
                .planned
                .saturating_sub(started.elapsed())
                .max(Duration::from_secs(3600));
            ledger.gap(left, cadence.min, cadence.max)
        };
        shared.status.lock().unwrap().gap_s = gap.as_secs();
        let wait = gap.saturating_sub(opened.elapsed());
        let state = if failures > 0 { "error" } else { "reading" };
        shared.feed(FEED_STATE, shared.feed_state(state, broadcast, Some(wait)));
        match nap(wait, stop, &mut sign_ins) {
            Nap::Stopped => return Exit::Stopped,
            Nap::SignedIn => renew = true,
            Nap::Slept => {}
        }
    }
}

/// One `superChatEvents.list` (1 unit) for Super Chats sent while the engine was down
/// (#257). Oldest first, so equal ones pair with their live twins in order. Never retried:
/// a failure costs the backfill, not the reader.
fn backfill(api: &crate::youtube::Api, ledger: &Ledger, sink: &Sink, shared: &Shared) {
    if !ledger.allows(1) {
        tracing::info!("youtube: no Super Chat backfill, the quota is nearly used");
        return;
    }
    let list = match api.super_chat_events() {
        Ok(l) => l,
        Err(e) => {
            let e = match e {
                OpenError::Other(e) => e,
                OpenError::Unauthorized => "the sign-in expired".into(),
                OpenError::Quota => "YouTube says the quota is used up".into(),
                OpenError::Ended => "the channel's Super Chats aren't available".into(),
            };
            tracing::warn!("youtube: Super Chat backfill skipped: {e}");
            return;
        }
    };
    let mut events: Vec<_> = list["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(to_backfill_event)
        .collect();
    events.sort_by_key(|e| parse_rfc3339(&e.at));
    let (seen, mut new) = (events.len(), 0u64);
    for e in events {
        match sink(e) {
            Ok(true) => new += 1,
            Ok(false) => {}
            Err(err) => tracing::warn!("youtube: backfilled Super Chat not recorded: {err}"),
        }
    }
    tracing::info!(new, seen, "youtube Super Chat backfill");
    let mut st = shared.status.lock().unwrap();
    st.backfilled += new;
    st.events += new;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    fn utc(y: i64, m: i64, d: i64, h: i64) -> u64 {
        (days_from_civil(y, m, d) * 86_400 + h * 3600) as u64
    }

    #[test]
    fn the_quota_day_turns_over_at_pacific_midnight() {
        // Winter: UTC−8.
        assert_eq!(pacific_day(utc(2026, 12, 6, 7)), "2026-12-05");
        assert_eq!(pacific_day(utc(2026, 12, 6, 8)), "2026-12-06");
        // Summer: UTC−7.
        assert_eq!(pacific_day(utc(2026, 7, 1, 6)), "2026-06-30");
        assert_eq!(pacific_day(utc(2026, 7, 1, 7)), "2026-07-01");
        // 2026: DST from Sunday 8 March 10:00 UTC to Sunday 1 November 09:00 UTC.
        assert_eq!(pacific_day(utc(2026, 3, 8, 9)), "2026-03-08"); // 01:00 PST
        assert_eq!(pacific_day(utc(2026, 3, 9, 6)), "2026-03-08"); // 23:00 PDT
        assert_eq!(pacific_day(utc(2026, 3, 9, 7)), "2026-03-09");
        assert_eq!(pacific_day(utc(2026, 11, 2, 7)), "2026-11-01"); // 23:00 PST
        assert_eq!(pacific_day(utc(2026, 11, 2, 8)), "2026-11-02");
    }

    #[test]
    fn the_ledger_resets_each_day_and_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("cw-ledger-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("youtube-quota.json");
        let _ = std::fs::remove_file(&path);
        let l = Ledger::open(Some(path.clone()), DAILY_QUOTA);
        let day1 = utc(2026, 12, 6, 20);
        l.charge_at(50, day1);
        l.charge_at(5, day1);
        assert_eq!(l.used_at(day1), 55);
        let again = Ledger::open(Some(path.clone()), DAILY_QUOTA);
        assert_eq!(again.used_at(day1), 55, "read back after a restart");
        assert_eq!(again.used_at(utc(2026, 12, 7, 8)), 0, "a new Pacific day");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_cadence_stretches_as_the_quota_runs_down() {
        let (min, max) = (Duration::from_secs(20), Duration::from_secs(60));
        let six_h = Duration::from_secs(6 * 3600);
        let l = Ledger::open(None, DAILY_QUOTA);
        assert_eq!(l.gap(six_h, min, max), min, "a fresh day affords 20 s");
        // With no floor (the default, #539): 1,800 opens over 6 h, one every 12 s.
        let d = Cadence::default();
        assert_eq!(d.min, Duration::ZERO);
        assert_eq!(l.gap(six_h, d.min, d.max), Duration::from_secs(12));
        l.charge(6_000);
        // 3,000 units left under the cut = 600 opens over 6 h = 36 s.
        assert_eq!(l.gap(six_h, min, max), Duration::from_secs(36));
        l.charge(2_800);
        assert_eq!(l.gap(six_h, min, max), max);
        assert!(l.warning());
        assert!(l.events_allowed(), "8,800 + 5 is still under 9,000");
        l.charge(196);
        assert!(!l.events_allowed(), "8,996 + 5 crosses the 90 % cut");
        assert_eq!(Cadence::with_min(Duration::from_secs(1)).min.as_secs(), 1);
        assert_eq!(
            Cadence::with_min(Duration::from_secs(600)).min,
            Cadence::default().max
        );
    }

    #[test]
    fn costs_follow_youtubes_table() {
        assert_eq!(cost("GET", "liveBroadcasts"), 1);
        assert_eq!(cost("POST", "liveBroadcasts"), 1);
        assert_eq!(cost("PUT", "liveBroadcasts"), 1);
        assert_eq!(cost("POST", "liveBroadcasts/bind"), 1);
        assert_eq!(cost("POST", "liveBroadcasts/transition"), 1);
        assert_eq!(cost("POST", "liveStreams"), 1);
        assert_eq!(cost("PUT", "videos"), 50);
        assert_eq!(
            cost("POST", "somethingNew"),
            50,
            "unknown writes count high"
        );
        assert_eq!(cost("GET", "liveChat/messages/stream"), 5);
        assert_eq!(cost("POST", "liveChat/messages"), 20, "a poll opening");
        assert_eq!(cost("POST", "liveChat/messages/transition"), 20);
    }

    fn quota(toml: &str) -> (Quota, Vec<String>) {
        Quota::from_extra(&toml.parse().unwrap())
    }

    #[test]
    fn the_quota_settings_come_from_the_config() {
        assert_eq!(quota(""), (Quota::default(), vec![]));
        assert_eq!(
            quota("[youtube]\ndevice_client_id = \"x\"").0,
            Quota::default()
        );
        let (q, problems) = quota("[youtube]\ndaily_quota = 50000\nplanned_hours = 10.5");
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!((q.daily, q.planned.as_secs()), (50_000, 37_800));
        assert_eq!(
            quota("[youtube]\nplanned_hours = 12").0.planned.as_secs(),
            43_200
        );
        for bad in [
            "daily_quota = 0",
            "daily_quota = -5",
            "daily_quota = \"lots\"",
            "planned_hours = 0",
            "planned_hours = 25",
            "planned_hours = nan",
        ] {
            let (q, problems) = quota(&format!("[youtube]\n{bad}"));
            assert_eq!(q, Quota::default(), "{bad}");
            assert_eq!(problems.len(), 1, "{bad}");
        }
    }

    #[test]
    fn a_bigger_quota_moves_the_marks_and_the_pace() {
        let l = Ledger::open_with(
            None,
            &quota("[youtube]\ndaily_quota = 100000\nplanned_hours = 10").0,
        );
        l.charge(9_500);
        assert!(
            !l.warning() && l.events_allowed(),
            "well under a tenth of the day"
        );
        assert_eq!(l.status()["budget"], 100_000);
        // 80,500 units under the cut = 16,100 opens over 10 h.
        assert_eq!(l.planned(), Duration::from_secs(36_000));
        let gap = l.gap(l.planned(), Duration::ZERO, Duration::from_secs(60));
        assert_eq!(gap.as_millis(), 36_000_000 / 16_100);
    }

    #[test]
    fn uploads_are_counted_apart_from_the_units() {
        let dir = std::env::temp_dir().join(format!("cw-ledger-up-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("youtube-quota.json");
        // A file from before uploads were counted still reads back.
        let today = pacific_day(now_secs());
        std::fs::write(&path, json!({"day": today, "units": 7}).to_string()).unwrap();
        let l = Ledger::open(Some(path.clone()), DAILY_QUOTA);
        for _ in 0..DAILY_UPLOADS {
            assert!(l.upload_allowed());
            l.charge_upload();
        }
        assert!(!l.upload_allowed());
        assert_eq!(l.used(), 7, "uploads take no units");
        let again = Ledger::open(Some(path), DAILY_QUOTA);
        assert!(!again.upload_allowed(), "read back after a restart");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn objects_are_split_as_they_arrive() {
        let mut s = Splitter::default();
        let text = r#"[{"a": "x}{\"", "b": {"c": 1}},
{"items": []}]"#;
        let mut got = Vec::new();
        for chunk in text.as_bytes().chunks(3) {
            got.extend(s.feed(chunk));
        }
        assert_eq!(
            got,
            vec![json!({"a": "x}{\"", "b": {"c": 1}}), json!({"items": []})]
        );
    }

    // ---------- against a stand-in for YouTube ----------

    fn author(id: &str, name: &str) -> Value {
        json!({"channelId": id, "displayName": name, "channelUrl": "http://x.invalid",
               "profileImageUrl": "https://x.invalid/p.jpg", "isChatSponsor": false})
    }

    fn msg(id: &str, kind: &str, details: (&str, Value), who: (&str, &str)) -> Value {
        let mut snippet = json!({"type": kind, "liveChatId": "CHAT", "authorChannelId": who.0,
                                 "publishedAt": "2026-12-06T09:00:01+00:00",
                                 "hasDisplayContent": true, "displayMessage": "shown"});
        if !details.0.is_empty() {
            snippet[details.0] = details.1;
        }
        json!({"kind": "youtube#liveChatMessage", "id": id, "snippet": snippet,
               "authorDetails": author(who.0, who.1)})
    }

    /// One of each kind (shapes from R19's fixtures), plus what's ignored.
    fn every_kind() -> Vec<Value> {
        let viewer = ("UCviewer", "Viewer One");
        let member = ("UCmember", "New Member");
        vec![
            msg(
                "M1",
                "textMessageEvent",
                ("textMessageDetails", json!({"messageText": "hi"})),
                viewer,
            ),
            msg(
                "M2",
                "superChatEvent",
                (
                    "superChatDetails",
                    json!({"amountMicros": "5000000",
                "currency": "USD", "amountDisplayString": "$5.00", "userComment": "for the bench", "tier": 2}),
                ),
                viewer,
            ),
            msg(
                "M3",
                "superStickerEvent",
                (
                    "superStickerDetails",
                    json!({"amountMicros": "2000000",
                "currency": "CAD", "amountDisplayString": "CA$2.00", "tier": 1,
                "superStickerMetadata": {"stickerId": "s1", "altText": "thumbs up"}}),
                ),
                viewer,
            ),
            msg(
                "M4",
                "newSponsorEvent",
                (
                    "newSponsorDetails",
                    json!({"memberLevelName": "Bench Crew",
                "isUpgrade": false}),
                ),
                member,
            ),
            msg(
                "M5",
                "memberMilestoneChatEvent",
                (
                    "memberMilestoneChatDetails",
                    json!({
                "memberLevelName": "Bench Crew", "memberMonth": 6, "userComment": "six months"}),
                ),
                member,
            ),
            msg(
                "M6",
                "membershipGiftingEvent",
                (
                    "membershipGiftingDetails",
                    json!({
                "giftMembershipsCount": 5, "giftMembershipsLevelName": "Bench Crew"}),
                ),
                ("UCgifter", "Gift Giver"),
            ),
            msg(
                "M7",
                "giftMembershipReceivedEvent",
                (
                    "giftMembershipReceivedDetails",
                    json!({
                "memberLevelName": "Bench Crew", "gifterChannelId": "UCgifter",
                "associatedMembershipGiftingMessageId": "M6"}),
                ),
                viewer,
            ),
            msg(
                "M8",
                "userBannedEvent",
                (
                    "userBannedDetails",
                    json!({"banType": "temporary",
                "bannedUserDetails": {"channelId": "UCtroll", "displayName": "Troll"}}),
                ),
                ("UCmod", "Mod"),
            ),
            msg("M9", "tombstone", ("", Value::Null), viewer),
        ]
    }

    #[test]
    fn each_paid_and_membership_kind_maps_to_the_model() {
        let got: Vec<_> = every_kind().iter().filter_map(to_event).collect();
        let kinds: Vec<_> = got
            .iter()
            .map(|e| (e.platform_id.as_deref().unwrap(), e.kind))
            .collect();
        assert_eq!(
            kinds,
            vec![
                ("M2", Kind::SuperChat),
                ("M3", Kind::SuperSticker),
                ("M4", Kind::Member),
                ("M5", Kind::MemberMilestone),
                ("M6", Kind::MemberGift),
                ("M7", Kind::Member),
            ],
            "chat, bans and tombstones aren't events"
        );
        assert!(
            got[..5]
                .iter()
                .all(|e| !e.gifted && e.gift_platform_id.is_none())
        );
        let received = &got[5];
        assert!(
            received.gifted,
            "a gift receipt is a gifted member, never counted"
        );
        assert_eq!(received.gift_platform_id.as_deref(), Some("M6"));
        assert_eq!(
            received.user.display, "Viewer One",
            "the recipient, not the gifter"
        );
        assert_eq!(
            received.amount,
            Some(Amount::Subs {
                count: 1,
                tier: Some("Bench Crew".into())
            })
        );
        let sc = &got[0];
        assert_eq!(sc.platform, Platform::Youtube);
        assert_eq!(
            sc.amount,
            Some(Amount::Money {
                micros: 5_000_000,
                currency: "USD".into()
            })
        );
        assert_eq!(sc.usd_cents, Some(500));
        assert_eq!(sc.message.as_deref(), Some("for the bench"));
        assert_eq!(sc.user.display, "Viewer One");
        assert_eq!(sc.user.id.as_deref(), Some("UCviewer"));
        assert_eq!(sc.at, "2026-12-06T09:00:01+00:00");
        assert_eq!(got[1].usd_cents, None, "no conversion between currencies");
        assert_eq!(
            got[2].amount,
            Some(Amount::Subs {
                count: 1,
                tier: Some("Bench Crew".into())
            })
        );
        assert_eq!(got[3].message.as_deref(), Some("six months"));
        assert_eq!(
            got[4].amount,
            Some(Amount::Subs {
                count: 5,
                tier: Some("Bench Crew".into())
            })
        );
        for e in &got {
            let v = serde_json::to_value(e).unwrap().to_string();
            assert!(
                !v.contains("profileImageUrl") && !v.contains("channelUrl"),
                "only model fields: {v}"
            );
        }
    }

    #[test]
    fn a_ban_and_a_tombstone_map_to_removals() {
        let all = every_kind();
        let got: Vec<_> = all.iter().filter_map(to_removal).collect();
        assert_eq!(
            got,
            vec![
                Removal {
                    platform: Platform::Youtube,
                    user: User {
                        id: Some("UCtroll".into()),
                        login: None,
                        display: "Troll".into(),
                        anonymous: false,
                    },
                    message_id: None,
                    event_id: None,
                },
                Removal {
                    platform: Platform::Youtube,
                    user: User::default(),
                    message_id: None,
                    event_id: Some("M9".into()),
                },
            ],
            "the banned channel, not the moderator; the tombstone by its own id"
        );
        // A ban with no channel, or a tombstone with no usable id, removes nothing.
        let no_channel = msg(
            "B1",
            "userBannedEvent",
            (
                "userBannedDetails",
                json!({"bannedUserDetails": {"displayName": "Troll"}}),
            ),
            ("UCmod", "Mod"),
        );
        assert_eq!(to_removal(&no_channel), None);
        let mut long = msg("T", "tombstone", ("", Value::Null), ("UC1", "a"));
        long["id"] = "x".repeat(MAX_PLATFORM_ID + 1).into();
        assert_eq!(to_removal(&long), None);
        assert_eq!(to_removal(&all[1]), None, "a Super Chat isn't a removal");
    }

    #[test]
    fn oversized_fields_are_clipped_and_broken_items_skipped() {
        let long = "x".repeat(MAX_MESSAGE + 50);
        let item = msg(
            "L1",
            "superChatEvent",
            (
                "superChatDetails",
                json!({"amountMicros": "1000000",
            "currency": "USD", "userComment": long}),
            ),
            ("UC1", &"n".repeat(MAX_NAME + 10)),
        );
        let e = to_event(&item).unwrap();
        assert_eq!(e.message.unwrap().chars().count(), MAX_MESSAGE);
        assert_eq!(e.user.display.chars().count(), MAX_NAME);
        let no_amount = msg(
            "L2",
            "superChatEvent",
            ("superChatDetails", json!({})),
            ("UC1", "a"),
        );
        assert_eq!(to_event(&no_amount), None);
    }

    /// The stand-in's state: which open this is, and what each request was.
    #[derive(Default)]
    struct Fake {
        opens: Vec<Option<String>>,
        requests: Vec<String>,
    }

    type Answer = Box<dyn Fn(&str, &mut Fake) -> (u16, Vec<String>) + Send>;

    /// A stand-in for the Data API: answers by path. A streaming answer is several chunks,
    /// sent with a pause between them, like `streamList` pushing messages.
    fn fake(answer: Answer) -> (String, Arc<Mutex<Fake>>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let state = Arc::new(Mutex::new(Fake::default()));
        let st = state.clone();
        std::thread::spawn(move || {
            for conn in l.incoming() {
                let mut c = conn.unwrap();
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                let end = loop {
                    if let Some(i) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                        break i + 4;
                    }
                    match c.read(&mut buf) {
                        Ok(0) | Err(_) => break req.len(),
                        Ok(n) => req.extend_from_slice(&buf[..n]),
                    }
                };
                let head = String::from_utf8_lossy(&req[..end]).to_string();
                // Read any body too: closing with unread bytes makes Windows send a reset.
                let length: usize = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse().ok())?
                    })
                    .unwrap_or(0);
                while req.len() < end + length {
                    match c.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => req.extend_from_slice(&buf[..n]),
                    }
                }
                let path = head.split(' ').nth(1).unwrap_or_default().to_string();
                let (status, chunks) = {
                    let mut f = st.lock().unwrap();
                    f.requests.push(path.clone());
                    answer(&path, &mut f)
                };
                let _ = write!(
                    c,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
                );
                for chunk in chunks {
                    let _ = write!(c, "{:x}\r\n{chunk}\r\n", chunk.len());
                    let _ = c.flush();
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = write!(c, "0\r\n\r\n");
                // Close our side cleanly so the client reads the whole answer first.
                let _ = c.flush();
                let _ = c.shutdown(std::net::Shutdown::Write);
                let _ = c.set_read_timeout(Some(Duration::from_secs(1)));
                let _ = c.read(&mut buf);
            }
        });
        (base, state)
    }

    fn page_token(path: &str) -> Option<String> {
        path.split(['?', '&'])
            .find_map(|kv| kv.strip_prefix("pageToken="))
            .map(str::to_string)
    }

    fn broadcast_answer(path: &str) -> Option<(u16, Vec<String>)> {
        path.starts_with("/liveBroadcasts").then(|| {
            (
                200,
                vec![
                    json!({"items": [{"id": "B1", "snippet": {"liveChatId": "CHAT"}}]}).to_string(),
                ],
            )
        })
    }

    fn quick() -> Cadence {
        Cadence {
            min: Duration::from_millis(30),
            max: Duration::from_millis(200),
            planned: Duration::from_secs(6 * 3600),
            retry: Duration::from_millis(30),
            grace: Duration::ZERO,
        }
    }

    /// A sink that de-dups by platform id, like the store.
    fn store() -> (Sink, Arc<Mutex<Vec<StreamEvent>>>) {
        let got = Arc::new(Mutex::new(Vec::<StreamEvent>::new()));
        let g = got.clone();
        let sink: Sink = Arc::new(move |e: StreamEvent| {
            let mut g = g.lock().unwrap();
            if g.iter().any(|x| x.platform_id == e.platform_id) {
                return Ok(false);
            }
            g.push(e);
            Ok(true)
        });
        (sink, got)
    }

    fn connect_to(base: &str, ledger: &Arc<Ledger>) -> Connect {
        let (base, ledger) = (base.to_string(), ledger.clone());
        Arc::new(move || {
            Ok(Arc::new(crate::youtube::Api::at(
                &base,
                "test-token",
                Some(ledger.clone()),
            )))
        })
    }

    fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
        let until = Instant::now() + Duration::from_secs(10);
        while !f() {
            assert!(Instant::now() < until, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn every_kind_arrives_over_the_stream_and_a_reopen_carries_on_without_duplicates() {
        let (base, fake_state) = fake(Box::new(|path, f| {
            if let Some(a) = broadcast_answer(path) {
                return a;
            }
            assert!(path.starts_with("/liveChat/messages/stream"), "{path}");
            assert!(
                !path.contains("liveChat/messages?"),
                "never liveChatMessages.list"
            );
            f.opens.push(page_token(path));
            let all = every_kind();
            let resp = |items: &[Value], next: &str| {
                json!({"kind": "youtube#liveChatMessageListResponse", "items": items,
                       "nextPageToken": next})
                .to_string()
            };
            match f.opens.len() {
                // The first open: two pushes as the chat goes, then the server closes.
                1 => (
                    200,
                    vec![
                        "[".into(),
                        resp(&all[..4], "P1"),
                        ",".into(),
                        resp(&all[4..7], "P2"),
                        "]".into(),
                    ],
                ),
                // The cut: half a response, then the connection drops.
                2 => (
                    200,
                    vec!["[".into(), resp(&all[7..], "P3")[..40].to_string()],
                ),
                // Resumed from P2 (P3 never arrived whole): YouTube sends M8–M9 again, and a
                // repeat of M6 that the store must drop.
                3 => (
                    200,
                    vec![resp(
                        &[all[5].clone(), all[7].clone(), all[8].clone()],
                        "P3",
                    )],
                ),
                _ => (200, vec![resp(&[], "P3")]),
            }
        }));
        let ledger = Ledger::open(None, DAILY_QUOTA);
        let (sink, got) = store();
        let r = Reader::spawn(
            "B1".into(),
            connect_to(&base, &ledger),
            ledger.clone(),
            sink,
            quick(),
        );
        wait_for("four opens", || r.status()["opens"].as_u64() >= Some(4));
        r.stop();
        let ids: Vec<_> = got
            .lock()
            .unwrap()
            .iter()
            .map(|e| e.platform_id.clone().unwrap())
            .collect();
        assert_eq!(ids, ["M2", "M3", "M4", "M5", "M6", "M7"], "each kind once");
        let f = fake_state.lock().unwrap();
        assert_eq!(
            &f.opens[..4],
            &[
                None,
                Some("P2".into()),
                Some("P2".into()),
                Some("P3".into())
            ]
        );
        assert!(
            f.requests.iter().all(|p| !p.contains("test-token")),
            "the token stays in the header"
        );
        let st = r.status();
        assert!(st["opens"].as_u64().unwrap() >= 4);
        assert_eq!(st["events"], 6);
        // One broadcast lookup (1 unit) and 5 units per open.
        let opens = st["opens"].as_u64().unwrap();
        assert!(
            ledger.used() > OPEN_COST * opens,
            "5 per open, and the lookup"
        );
    }

    #[test]
    fn by_default_it_reopens_as_soon_as_youtube_closes() {
        let opened = Arc::new(Mutex::new(Vec::<Instant>::new()));
        let o = opened.clone();
        let (base, _) = fake(Box::new(move |path, _| {
            if let Some(a) = broadcast_answer(path) {
                return a;
            }
            o.lock().unwrap().push(Instant::now());
            let resp = json!({"items": [], "nextPageToken": "P"}).to_string();
            (200, vec!["[".into(), resp, "]".into()])
        }));
        // A day with quota to spare: the ledger doesn't hold it back (#539).
        let ledger = Ledger::open(None, 100_000_000);
        let (sink, _) = store();
        let r = Reader::spawn(
            "B1".into(),
            connect_to(&base, &ledger),
            ledger,
            sink,
            Cadence::default(),
        );
        wait_for("three opens", || opened.lock().unwrap().len() >= 3);
        r.stop();
        let at = opened.lock().unwrap();
        for w in at.windows(2) {
            assert!(
                w[1] - w[0] < Duration::from_secs(2),
                "reopened {:?} after the last open, not at once",
                w[1] - w[0]
            );
        }
    }

    /// A `superChatEvents.list` item (#257).
    fn sce(id: &str, who: &str, micros: &str, currency: &str, at: &str) -> Value {
        json!({"kind": "youtube#superChatEvent", "id": id, "etag": "e",
               "snippet": {"channelId": "UCme",
                           "supporterDetails": {"channelId": who, "displayName": format!("{who} name"),
                                                "channelUrl": "https://example.invalid/x",
                                                "profileImageUrl": "https://example.invalid/y.png"},
                           "commentText": format!("{id} says hi"), "createdAt": at,
                           "amountMicros": micros, "currency": currency,
                           "displayString": "$5.00", "messageType": 1,
                           "isSuperStickerEvent": false}})
    }

    #[test]
    fn a_super_chat_event_maps_to_a_backfilled_event() {
        let e = to_backfill_event(&sce(
            "E1",
            "UCviewer",
            "5000000",
            "usd",
            "2026-12-07T20:00:00Z",
        ))
        .unwrap();
        assert_eq!(e.platform_id.as_deref(), Some("superChatEvents:E1"));
        assert!(e.is_backfilled());
        assert_eq!(e.kind, Kind::SuperChat);
        assert_eq!(e.platform, Platform::Youtube);
        assert_eq!(
            e.amount,
            Some(Amount::Money {
                micros: 5_000_000,
                currency: "USD".into()
            })
        );
        assert_eq!(e.usd_cents, Some(500));
        assert_eq!(e.user.id.as_deref(), Some("UCviewer"));
        assert_eq!(e.user.display, "UCviewer name");
        assert_eq!(e.message.as_deref(), Some("E1 says hi"));
        assert_eq!(e.at, "2026-12-07T20:00:00Z");
        assert!(!e.test);
        let json = serde_json::to_string(&e).unwrap();
        assert!(!json.contains("example.invalid"), "no avatars or URLs");

        let mut sticker = sce("E2", "UCv", "200000000", "JPY", "2026-12-07T20:00:00Z");
        sticker["snippet"]["isSuperStickerEvent"] = json!(true);
        let s = to_backfill_event(&sticker).unwrap();
        assert_eq!(s.kind, Kind::SuperSticker);
        assert_eq!(s.message, None, "a sticker carries no text");
        assert_eq!(s.usd_cents, None, "no conversion between currencies");

        for broken in [
            sce("", "UCv", "1", "USD", "2026-12-07T20:00:00Z"),
            sce("E3", "UCv", "lots", "USD", "2026-12-07T20:00:00Z"),
            sce("E4", "UCv", "1", "USD", "yesterday"),
            sce(
                &"x".repeat(MAX_PLATFORM_ID),
                "UCv",
                "1",
                "USD",
                "2026-12-07T20:00:00Z",
            ),
            json!({"id": "E5", "snippet": {"createdAt": "2026-12-07T20:00:00Z"}}),
        ] {
            assert_eq!(to_backfill_event(&broken), None, "{broken}");
        }
    }

    /// #257: with `backfill`, one `superChatEvents.list` right after the first open's backlog,
    /// never again; oldest first, under the backfill prefix, 1 unit.
    #[test]
    fn the_backfill_is_read_once_after_the_first_open() {
        let (base, fake_state) = fake(Box::new(|path, f| {
            if let Some(a) = broadcast_answer(path) {
                return a;
            }
            if path.starts_with("/superChatEvents") {
                assert!(path.contains("part=snippet") && path.contains("maxResults=50"));
                return (
                    200,
                    vec![
                        json!({"items": [
                            sce("E2", "UCb", "10000000", "USD", "2026-12-07T20:05:00Z"),
                            sce("E1", "UCa", "5000000", "USD", "2026-12-07T20:00:00Z"),
                        ]})
                        .to_string(),
                    ],
                );
            }
            f.opens.push(page_token(path));
            let items = if f.opens.len() == 1 {
                vec![msg(
                    "L1",
                    "superChatEvent",
                    (
                        "superChatDetails",
                        json!({"amountMicros": "5000000", "currency": "USD"}),
                    ),
                    ("UCa", "A"),
                )]
            } else {
                vec![]
            };
            (
                200,
                vec![json!({"items": items, "nextPageToken": "P1"}).to_string()],
            )
        }));
        let ledger = Ledger::open(None, DAILY_QUOTA);
        let (sink, got) = store();
        let r = Reader::spawn_with(
            "B1".into(),
            connect_to(&base, &ledger),
            ledger.clone(),
            sink,
            quick(),
            Options {
                backfill: true,
                ..Options::default()
            },
        );
        wait_for("three opens", || r.status()["opens"].as_u64() >= Some(3));
        r.stop();
        let ids: Vec<_> = got
            .lock()
            .unwrap()
            .iter()
            .map(|e| e.platform_id.clone().unwrap())
            .collect();
        // The stand-in sink only de-dups by id; the store matches E1 to L1 (see its tests).
        assert_eq!(
            ids,
            ["L1", "superChatEvents:E1", "superChatEvents:E2"],
            "the backlog first, then the backfill oldest first"
        );
        let f = fake_state.lock().unwrap();
        let at = |p: &str| f.requests.iter().position(|r| r.starts_with(p));
        let backfills = f
            .requests
            .iter()
            .filter(|r| r.starts_with("/superChatEvents"))
            .count();
        assert_eq!(backfills, 1, "once: {:?}", f.requests);
        assert!(at("/liveChat/messages/stream") < at("/superChatEvents"));
        let st = r.status();
        assert_eq!(st["backfilled"], 2);
        assert_eq!(st["events"], 3);
        // The lookup and the backfill (1 each), and 5 per open.
        let opens = st["opens"].as_u64().unwrap();
        let used = ledger.used();
        assert!(
            used == 2 + OPEN_COST * opens || used == 2 + OPEN_COST * (opens + 1),
            "used {used} after {opens} opens"
        );
    }

    #[test]
    fn the_backfill_is_skipped_near_the_cut_and_a_failed_one_isnt_retried() {
        let answer = |status: u16| -> Answer {
            Box::new(move |path, f| {
                if let Some(a) = broadcast_answer(path) {
                    return a;
                }
                if path.starts_with("/superChatEvents") {
                    let e = json!({"error": {"code": status, "message": "no",
                                             "errors": [{"reason": "insufficientPermissions"}]}});
                    return (status, vec![e.to_string()]);
                }
                f.opens.push(page_token(path));
                (
                    200,
                    vec![json!({"items": [], "nextPageToken": "P1"}).to_string()],
                )
            })
        };
        // Refused: the reader reads on and never asks again.
        let (base, fake_state) = fake(answer(403));
        let ledger = Ledger::open(None, DAILY_QUOTA);
        let (sink, got) = store();
        let options = Options {
            backfill: true,
            ..Options::default()
        };
        let r = Reader::spawn_with(
            "B1".into(),
            connect_to(&base, &ledger),
            ledger.clone(),
            sink,
            quick(),
            options.clone(),
        );
        wait_for("three opens", || r.status()["opens"].as_u64() >= Some(3));
        r.stop();
        let f = fake_state.lock().unwrap();
        let tries = f
            .requests
            .iter()
            .filter(|p| p.starts_with("/superChatEvents"));
        assert_eq!(tries.count(), 1);
        assert_eq!(r.status()["state"], "reading");
        assert!(got.lock().unwrap().is_empty());
        drop(f);

        // Near the 90 % cut, the one open left is the reader's, not the backfill's.
        let (base, fake_state) = fake(answer(200));
        let ledger = Ledger::open(None, 100);
        ledger.charge(84);
        let (sink, _) = store();
        let r = Reader::spawn_with(
            "B1".into(),
            connect_to(&base, &ledger),
            ledger.clone(),
            sink,
            quick(),
            options,
        );
        wait_for("the cut", || r.status()["state"] == "paused");
        r.stop();
        let f = fake_state.lock().unwrap();
        assert_eq!(f.opens.len(), 1);
        assert!(
            !f.requests.iter().any(|p| p.starts_with("/superChatEvents")),
            "{:?}",
            f.requests
        );
        assert_eq!(ledger.used(), 90);
    }

    /// #256: a ban and a tombstone in the stream reach the removal sink in order, after the
    /// events they take away; a page read again sends them again (the store ignores repeats).
    #[test]
    fn bans_and_tombstones_reach_the_removal_sink_in_order() {
        let (base, _) = fake(Box::new(|path, f| {
            if let Some(a) = broadcast_answer(path) {
                return a;
            }
            f.opens.push(page_token(path));
            let all = every_kind();
            let mut sc = all[1].clone();
            sc["id"] = "M9".into(); // the Super Chat that's tombstoned below
            let mut troll = all[2].clone();
            troll["authorDetails"]["channelId"] = "UCtroll".into();
            let items = match f.opens.len() {
                1 => vec![sc, troll, all[7].clone(), all[8].clone()],
                _ => vec![],
            };
            (
                200,
                vec![json!({"items": items, "nextPageToken": "P1"}).to_string()],
            )
        }));
        let ledger = Ledger::open(None, DAILY_QUOTA);
        let order = Arc::new(Mutex::new(Vec::<String>::new()));
        let o = order.clone();
        let sink: Sink = Arc::new(move |e: StreamEvent| {
            o.lock()
                .unwrap()
                .push(format!("event {}", e.platform_id.unwrap()));
            Ok(true)
        });
        let o = order.clone();
        let removals: RemovalSink = Arc::new(move |r: Removal| {
            let what = match (&r.event_id, &r.user.id) {
                (Some(id), _) => format!("tombstone {id}"),
                (None, Some(ch)) => format!("ban {ch}"),
                _ => "?".into(),
            };
            o.lock().unwrap().push(what);
            Ok(())
        });
        let r = Reader::spawn_with(
            "B1".into(),
            connect_to(&base, &ledger),
            ledger,
            sink,
            quick(),
            Options {
                removals: Some(removals),
                ..Options::default()
            },
        );
        wait_for("both removals", || r.status()["removals"] == 2);
        r.stop();
        assert_eq!(
            *order.lock().unwrap(),
            ["event M9", "event M3", "ban UCtroll", "tombstone M9"]
        );
        assert_eq!(r.status()["events"], 2);
    }

    #[test]
    fn a_polls_tally_and_its_close_reach_the_poll_sink_and_the_chat_id_is_known() {
        let poll = |status: &str, a: &str, b: &str| {
            json!({"id": "P-1", "snippet": {"type": "pollEvent", "pollDetails": {
                "status": status, "metadata": {"questionText": "Q", "options": [
                    {"optionText": "x", "tally": a}, {"optionText": "y", "tally": b}]}}}})
        };
        let (base, _) = fake(Box::new(move |path, f| {
            if let Some(a) = broadcast_answer(path) {
                return a;
            }
            f.opens.push(page_token(path));
            let page = match f.opens.len() {
                1 => json!({"items": [], "activePollItem": poll("active", "1", "2"),
                            "nextPageToken": "P1"}),
                2 => json!({"items": [poll("closed", "3", "5")], "nextPageToken": "P2"}),
                _ => json!({"items": [], "nextPageToken": "P3"}),
            };
            (200, vec![page.to_string()])
        }));
        let ledger = Ledger::open(None, DAILY_QUOTA);
        let seen = Arc::new(Mutex::new(Vec::<PollUpdate>::new()));
        let s = seen.clone();
        let r = Reader::spawn_with(
            "B1".into(),
            connect_to(&base, &ledger),
            ledger,
            Arc::new(|_| Ok(true)),
            quick(),
            Options {
                polls: Some(Arc::new(move |u| s.lock().unwrap().push(u))),
                ..Options::default()
            },
        );
        wait_for("the closed poll", || {
            seen.lock().unwrap().iter().any(|u| u.closed)
        });
        assert!(r.live_chat_id().is_some(), "a poll can go in its chat");
        r.stop();
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].counts, vec![1, 2]);
        assert!(!seen[0].closed);
        let last = seen.iter().find(|u| u.closed).unwrap();
        assert_eq!(
            (last.platform_id.as_str(), last.counts.clone()),
            ("P-1", vec![3, 5])
        );
        assert_eq!(r.status()["events"], 0, "a poll isn't a stream event");
    }

    /// The plugin API's schemas, compiled, to check the feed's events against.
    fn feed_schema() -> (boon::Schemas, boon::SchemaIndex) {
        let base =
            "https://raw.githubusercontent.com/castwright/castwright/main/schemas/plugin/v1/";
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schemas/plugin/v1");
        let mut c = boon::Compiler::new();
        c.enable_format_assertions();
        for e in std::fs::read_dir(&dir).unwrap() {
            let name = e.unwrap().file_name().into_string().unwrap();
            if name.ends_with(".schema.json") {
                let v: Value =
                    serde_json::from_slice(&std::fs::read(dir.join(&name)).unwrap()).unwrap();
                c.add_resource(&format!("{base}{name}"), v).unwrap();
            }
        }
        let mut schemas = boon::Schemas::new();
        let idx = c
            .compile(
                &format!("{base}youtube-chat-feed.schema.json"),
                &mut schemas,
            )
            .unwrap();
        (schemas, idx)
    }

    fn fits(schemas: &boon::Schemas, idx: boon::SchemaIndex, event: &str, data: &Value) {
        let frame = json!({"event": event, "data": data});
        if let Err(e) = schemas.validate(&frame, idx) {
            panic!("{frame} doesn't fit youtube-chat-feed.schema.json: {e:#}");
        }
    }

    /// #529: every chat item the overlays show becomes a feed message, in the plugin API's
    /// shape; removals become deletes; polls and unknown kinds don't reach the feed.
    #[test]
    fn chat_items_map_to_the_feed() {
        let (schemas, idx) = feed_schema();
        let all = every_kind();
        let mut owner = all[0].clone();
        owner["authorDetails"]["isChatOwner"] = true.into();
        owner["authorDetails"]["isChatModerator"] = true.into();
        owner["authorDetails"]["isVerified"] = true.into();
        let m = to_feed_message(&owner, "B1").unwrap();
        assert_eq!(
            m,
            json!({"id": "M1", "at": "2026-12-06T09:00:01+00:00", "platform": "youtube",
                   "video": "B1",
                   "user": {"id": "UCviewer", "display": "Viewer One",
                            "roles": ["broadcaster", "moderator", "verified"],
                            "avatar": "https://x.invalid/p.jpg"},
                   "parts": [{"type": "text", "text": "hi"}],
                   "kind": "chat", "type": "textMessageEvent"})
        );
        fits(&schemas, idx, FEED_MESSAGE, &m);

        let sc = to_feed_message(&all[1], "B1").unwrap();
        assert_eq!(
            (&sc["kind"], &sc["amount"], &sc["tier"], &sc["system"]),
            (
                &json!("highlight"),
                &json!("$5.00"),
                &json!(2),
                &json!("shown")
            )
        );
        assert_eq!(
            sc["parts"],
            json!([{"type": "text", "text": "for the bench"}])
        );
        // A sticker and a new member have no text of their own.
        let sticker = to_feed_message(&all[2], "B1").unwrap();
        assert_eq!(sticker["parts"], json!([]));
        let mut member = all[3].clone();
        member["authorDetails"]["isChatSponsor"] = true.into();
        let member = to_feed_message(&member, "B1").unwrap();
        assert_eq!(member["user"]["roles"], json!(["member"]));
        for item in &all[..7] {
            let m = to_feed_message(item, "B1").expect("every chat kind");
            fits(&schemas, idx, FEED_MESSAGE, &m);
        }

        assert_eq!(
            to_feed_message(&all[7], "B1"),
            None,
            "a ban isn't a message"
        );
        assert_eq!(to_feed_message(&all[8], "B1"), None, "nor a tombstone");
        let (ban, data) = to_feed_removal(&all[7]).unwrap();
        assert_eq!(
            (ban, &data),
            (
                FEED_DELETE_USER,
                &json!({"platform": "youtube", "user": {"id": "UCtroll"}})
            )
        );
        fits(&schemas, idx, ban, &data);
        let (gone, data) = to_feed_removal(&all[8]).unwrap();
        assert_eq!(
            (gone, &data),
            (FEED_DELETE, &json!({"platform": "youtube", "id": "M9"}))
        );
        fits(&schemas, idx, gone, &data);
        assert_eq!(to_feed_removal(&all[0]), None);

        let poll = json!({"id": "P-1", "snippet": {"type": "pollEvent", "pollDetails": {}}});
        assert_eq!(to_feed_message(&poll, "B1"), None);
        let ended = msg("E", "chatEndedEvent", ("", Value::Null), ("UCx", "X"));
        assert_eq!(to_feed_message(&ended, "B1"), None);
        let mut empty = all[0].clone();
        empty["snippet"]["textMessageDetails"]["messageText"] = "".into();
        assert_eq!(to_feed_message(&empty, "B1"), None, "no empty lines");
        let mut long = all[0].clone();
        long["snippet"]["textMessageDetails"]["messageText"] = "é".repeat(1500).into();
        let text = to_feed_message(&long, "B1").unwrap()["parts"][0]["text"].clone();
        assert_eq!(
            text.as_str().unwrap().len(),
            2048,
            "cut to 2048 bytes, whole characters"
        );
        let mut http = all[0].clone();
        http["authorDetails"]["profileImageUrl"] = "http://x.invalid/p.jpg".into();
        assert!(
            to_feed_message(&http, "B1").unwrap()["user"]
                .get("avatar")
                .is_none()
        );

        for (state, next) in [
            ("reading", Some(Duration::from_secs(10))),
            ("stopped", None),
        ] {
            fits(&schemas, idx, FEED_STATE, &feed_state(state, "B1", next));
            // With the channel the video is on (#555).
            let mut with = feed_state(state, "B1", next);
            with["channel"] = json!({"id": "UC-bench", "title": "The Bench"});
            fits(&schemas, idx, FEED_STATE, &with);
        }
        assert_eq!(
            feed_state("reading", "B1", Some(Duration::from_secs(10)))["expect_s"],
            80
        );
    }

    /// #529: over the stream, the feed hears each chat item once and in order, removals
    /// whether or not there's a removal sink, its state after each open, and `stopped` at
    /// the end.
    #[test]
    fn the_feed_hears_chat_removals_and_the_readers_state() {
        let (base, _) = fake(Box::new(|path, f| {
            if let Some(a) = broadcast_answer(path) {
                return a;
            }
            f.opens.push(page_token(path));
            let all = every_kind();
            let items = match f.opens.len() {
                1 => vec![all[0].clone(), all[1].clone(), all[7].clone()],
                2 => vec![all[8].clone()],
                _ => vec![],
            };
            let next = format!("P{}", f.opens.len());
            (
                200,
                vec![json!({"items": items, "nextPageToken": next}).to_string()],
            )
        }));
        let ledger = Ledger::open(None, DAILY_QUOTA);
        let heard = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let h = heard.clone();
        let feed: FeedSink = Arc::new(move |event: &'static str, data: Value| {
            h.lock().unwrap().push((event.to_string(), data));
        });
        let r = Reader::spawn_with(
            "B1".into(),
            connect_to(&base, &ledger),
            ledger,
            Arc::new(|_| Ok(true)),
            quick(),
            Options {
                feed: Some(feed),
                ..Options::default()
            },
        );
        wait_for("three opens", || r.status()["opens"].as_u64() >= Some(3));
        r.stop();
        wait_for("stopped", || {
            heard
                .lock()
                .unwrap()
                .last()
                .is_some_and(|(_, d)| d["state"] == "stopped")
        });
        let heard = heard.lock().unwrap();
        let said: Vec<String> = heard
            .iter()
            .filter(|(e, _)| e != FEED_STATE)
            .map(|(e, d)| format!("{e} {}", d["id"].as_str().unwrap_or("-")))
            .collect();
        assert_eq!(
            said,
            [
                "chat.youtube.message M1",
                "chat.youtube.message M2",
                "chat.youtube.delete-user -",
                "chat.youtube.delete M9",
            ]
        );
        let states: Vec<&Value> = heard
            .iter()
            .filter(|(e, _)| e == FEED_STATE)
            .map(|(_, d)| d)
            .collect();
        assert!(states.len() >= 3, "{states:?}");
        assert_eq!(states[0]["state"], "reading");
        assert_eq!(states[0]["video"], "B1");
        assert!(states[0]["expect_s"].as_u64().unwrap() >= 70);
        // The first state follows the first open's messages.
        let first = heard.iter().position(|(e, _)| e == FEED_STATE).unwrap();
        assert_eq!(first, 3);
        assert_eq!(
            *states.last().unwrap(),
            &json!({"state": "stopped", "video": "B1", "expect_s": 0})
        );
    }

    #[test]
    fn without_a_removal_sink_bans_and_tombstones_are_skipped() {
        let (base, _) = fake(Box::new(|path, _| {
            if let Some(a) = broadcast_answer(path) {
                return a;
            }
            let all = every_kind();
            (
                200,
                vec![json!({"items": [all[7], all[8]], "nextPageToken": "P1"}).to_string()],
            )
        }));
        let ledger = Ledger::open(None, DAILY_QUOTA);
        let (sink, got) = store();
        let r = Reader::spawn(
            "B1".into(),
            connect_to(&base, &ledger),
            ledger,
            sink,
            quick(),
        );
        wait_for("reading", || r.status()["state"] == "reading");
        r.stop();
        assert!(got.lock().unwrap().is_empty());
        assert_eq!(r.status()["removals"], 0);
    }

    #[test]
    fn the_reader_stops_reopening_at_the_quota_cut() {
        let (base, fake_state) = fake(Box::new(|path, f| {
            if let Some(a) = broadcast_answer(path) {
                return a;
            }
            f.opens.push(page_token(path));
            (
                200,
                vec![json!({"items": [], "nextPageToken": "P"}).to_string()],
            )
        }));
        // A 1,000-unit day with 875 spent; the cut is 900. The chat lookup makes it 876, then
        // four opens fit (881, 886, 891, 896): a fifth would cross the cut.
        let ledger = Ledger::open(None, 1_000);
        ledger.charge(875);
        let (sink, _) = store();
        let r = Reader::spawn(
            "B1".into(),
            connect_to(&base, &ledger),
            ledger.clone(),
            sink,
            quick(),
        );
        wait_for("the pause", || r.status()["state"] == "paused");
        std::thread::sleep(Duration::from_millis(300));
        r.stop();
        let opens = fake_state.lock().unwrap().opens.len();
        assert_eq!(opens, 4, "876 after the lookup, then four opens to 896");
        assert!(
            ledger.used() <= 900,
            "never past the cut: {}",
            ledger.used()
        );
        let st = r.status();
        assert_eq!(st["quota"]["cut"], true);
        assert_eq!(st["quota"]["warning"], true);
    }

    #[test]
    fn an_ended_chat_stops_the_reader_and_an_expired_token_signs_in_again() {
        let (base, fake_state) = fake(Box::new(|path, f| {
            if let Some(a) = broadcast_answer(path) {
                return a;
            }
            f.opens.push(page_token(path));
            match f.opens.len() {
                1 => (401, vec![json!({"error": {"code": 401, "message": "expired"}}).to_string()]),
                _ => (403, vec![json!({"error": {"code": 403, "message": "The live chat is no longer live.",
                    "errors": [{"reason": "liveChatEnded"}]}}).to_string()]),
            }
        }));
        let ledger = Ledger::open(None, DAILY_QUOTA);
        let signins = Arc::new(Mutex::new(0));
        let (s, b, l) = (signins.clone(), base.clone(), ledger.clone());
        let connect: Connect = Arc::new(move || {
            *s.lock().unwrap() += 1;
            Ok(Arc::new(crate::youtube::Api::at(&b, "t", Some(l.clone()))))
        });
        let (sink, _) = store();
        let r = Reader::spawn("B1".into(), connect, ledger, sink, quick());
        wait_for("the end", || r.status()["state"] == "ended");
        assert_eq!(*signins.lock().unwrap(), 2, "signed in again after the 401");
        assert_eq!(fake_state.lock().unwrap().opens.len(), 2);
    }

    fn not_found() -> (u16, Vec<String>) {
        (
            404,
            vec![
                json!({"error": {"code": 404, "message": "The live chat was not found.",
                "errors": [{"reason": "liveChatNotFound"}]}})
                .to_string(),
            ],
        )
    }

    /// A reader on `base` that tells the feed its states.
    fn heard_reader(base: &str, cadence: Cadence) -> (Reader, Arc<Mutex<Vec<Value>>>) {
        let ledger = Ledger::open(None, DAILY_QUOTA);
        let heard = Arc::new(Mutex::new(Vec::<Value>::new()));
        let h = heard.clone();
        let feed: FeedSink = Arc::new(move |event: &'static str, data: Value| {
            if event == FEED_STATE {
                h.lock().unwrap().push(data);
            }
        });
        let r = Reader::spawn_with(
            "B1".into(),
            connect_to(base, &ledger),
            ledger,
            Arc::new(|_| Ok(true)),
            cadence,
            Options {
                feed: Some(feed),
                ..Options::default()
            },
        );
        (r, heard)
    }

    /// #624: right after go-live YouTube can say the chat isn't there yet. Inside the grace
    /// window that's retried on the backoff, with `error` on the feed, until the chat reads.
    #[test]
    fn a_chat_not_up_yet_at_go_live_is_retried_until_it_reads() {
        let (base, fake_state) = fake(Box::new(|path, f| {
            if let Some(a) = broadcast_answer(path) {
                return a;
            }
            f.opens.push(page_token(path));
            if f.opens.len() <= 2 {
                return not_found();
            }
            (
                200,
                vec![json!({"items": [], "nextPageToken": "P"}).to_string()],
            )
        }));
        let cadence = Cadence {
            grace: Duration::from_secs(60),
            ..quick()
        };
        let (r, heard) = heard_reader(&base, cadence);
        wait_for("reading", || r.status()["state"] == "reading");
        r.stop();
        assert!(fake_state.lock().unwrap().opens.len() >= 3);
        let heard = heard.lock().unwrap();
        let states: Vec<&str> = heard.iter().map(|d| d["state"].as_str().unwrap()).collect();
        assert_eq!(states[..2], ["error", "error"], "{states:?}");
        assert!(heard[0]["expect_s"].as_u64().unwrap() >= 70);
        assert_eq!(states[2], "reading", "{states:?}");
        assert!(!states.contains(&"ended"), "{states:?}");
    }

    /// #624: past the grace window "the chat is over" still ends the reader for good.
    #[test]
    fn a_chat_that_says_its_over_after_the_grace_window_ends_the_reader() {
        let (base, fake_state) = fake(Box::new(|path, f| {
            if let Some(a) = broadcast_answer(path) {
                return a;
            }
            f.opens.push(page_token(path));
            not_found()
        }));
        // 2 s: room for the first open plus a backed-off retry on a loaded CI runner. At
        // 300 ms a slow macOS runner fit only one (#652). Retries back off to `max` (200 ms),
        // so this still ends well inside `wait_for`'s 10 s.
        let cadence = Cadence {
            grace: Duration::from_secs(2),
            ..quick()
        };
        let (r, heard) = heard_reader(&base, cadence);
        wait_for("the end", || r.status()["state"] == "ended");
        let opens = fake_state.lock().unwrap().opens.len();
        assert!(opens >= 2, "retried inside the window: {opens} opens");
        let heard = heard.lock().unwrap();
        assert_eq!(heard[0]["state"], "error");
        assert_eq!(
            *heard.last().unwrap(),
            json!({"state": "ended", "video": "B1", "expect_s": 0})
        );
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            fake_state.lock().unwrap().opens.len(),
            opens,
            "no opens after the end"
        );
    }

    /// duplexchat#206: an ended reader that's then stopped (off air) says `stopped` once, so
    /// replies stop following a finished broadcast.
    #[test]
    fn an_ended_reader_says_stopped_once_when_its_stopped() {
        let (base, _) = fake(Box::new(|path, f| {
            if let Some(a) = broadcast_answer(path) {
                return a;
            }
            f.opens.push(page_token(path));
            not_found()
        }));
        let (r, heard) = heard_reader(&base, quick());
        wait_for("the end", || r.status()["state"] == "ended");
        r.stop();
        r.stop();
        drop(r);
        let heard = heard.lock().unwrap();
        let states: Vec<&str> = heard.iter().map(|d| d["state"].as_str().unwrap()).collect();
        assert_eq!(states, ["ended", "stopped"]);
        assert_eq!(
            *heard.last().unwrap(),
            json!({"state": "stopped", "video": "B1", "expect_s": 0})
        );
    }

    #[test]
    fn a_panic_in_the_sink_restarts_the_reader_from_the_same_page() {
        let (base, fake_state) = fake(Box::new(|path, f| {
            if let Some(a) = broadcast_answer(path) {
                return a;
            }
            f.opens.push(page_token(path));
            let all = every_kind();
            (
                200,
                vec![json!({"items": [all[1]], "nextPageToken": "P1"}).to_string()],
            )
        }));
        let ledger = Ledger::open(None, DAILY_QUOTA);
        let calls = Arc::new(Mutex::new(0));
        let c = calls.clone();
        let sink: Sink = Arc::new(move |_| {
            let n = {
                let mut n = c.lock().unwrap();
                *n += 1;
                *n
            };
            if n == 1 {
                panic!("a bug in the sink");
            }
            Ok(n == 2)
        });
        let r = Reader::spawn(
            "B1".into(),
            connect_to(&base, &ledger),
            ledger,
            sink,
            quick(),
        );
        wait_for("a restart and a second open", || {
            r.status()["restarts"] == 1 && fake_state.lock().unwrap().opens.len() >= 2
        });
        wait_for("reading again", || r.status()["state"] == "reading");
        r.stop();
        // The first open crashed before its page token was kept, so the restart re-read it.
        assert_eq!(fake_state.lock().unwrap().opens[1], None);
        assert_eq!(r.status()["events"], 1);
    }
    /// #272: a reader that started before anyone signed in waits on a backoff far longer
    /// than the test; only the sign-in signal can make it find the chat in time. A second
    /// sign-in while reading makes it sign in again at once.
    #[test]
    fn a_new_sign_in_reaches_the_reader_without_a_restart() {
        let (base, fake_state) = fake(Box::new(|path, f| {
            if let Some(a) = broadcast_answer(path) {
                return a;
            }
            f.opens.push(page_token(path));
            let all = every_kind();
            (
                200,
                vec![
                    json!({"items": [all[1]], "nextPageToken": format!("P{}", f.opens.len())})
                        .to_string(),
                ],
            )
        }));
        let ledger = Ledger::open(None, DAILY_QUOTA);
        let signed_in = Arc::new(AtomicBool::new(false));
        let connects = Arc::new(Mutex::new(0u32));
        let (s, b, l, n) = (
            signed_in.clone(),
            base.clone(),
            ledger.clone(),
            connects.clone(),
        );
        let connect: Connect = Arc::new(move || {
            *n.lock().unwrap() += 1;
            if !s.load(Ordering::SeqCst) {
                return Err("not signed in to YouTube".into());
            }
            Ok(Arc::new(crate::youtube::Api::at(&b, "t", Some(l.clone()))))
        });
        let (tx, rx) = tokio::sync::watch::channel(0u64);
        let (sink, got) = store();
        let slow = Cadence {
            min: Duration::from_millis(30),
            max: Duration::from_secs(600),
            planned: Duration::from_secs(6 * 3600),
            retry: Duration::from_secs(600),
            grace: Duration::ZERO,
        };
        let r = Reader::spawn_with_sign_ins("B1".into(), connect, ledger, sink, slow, Some(rx));
        wait_for("the failed sign-in", || r.status()["state"] == "error");
        assert!(fake_state.lock().unwrap().requests.is_empty());

        signed_in.store(true, Ordering::SeqCst);
        tx.send_modify(|n| *n += 1);
        wait_for("the chat's events", || got.lock().unwrap().len() == 1);
        wait_for("reading", || r.status()["state"] == "reading");
        let before = *connects.lock().unwrap();

        tx.send_modify(|n| *n += 1);
        wait_for("signing in again", || {
            *connects.lock().unwrap() == before + 1
        });
        r.stop();
    }
}
