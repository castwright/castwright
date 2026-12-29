// SPDX-License-Identifier: AGPL-3.0-or-later
//! Twitch EventSub over WebSocket (Phase 2d, #217): follows, subs, gifts, bits, raids,
//! redemptions, hype trains and charity donations, as [`StreamEvent`]s; and moderators'
//! chat removals, as [`Removal`]s (#259); and Twitch's own goals, as [`PlatformGoalUpdate`]s
//! (#279), seeded on each new socket from `GET /helix/goals`; and poll counts, as
//! [`PollUpdate`]s (#443), from `channel.poll.progress` and `channel.poll.end`; and ad breaks,
//! as [`AdBreak`]s (#870), from `channel.ad_break.begin`; and this channel's own raids going
//! out (#898), which tell End stream the raid went.
//!
//! The engine connects out to Twitch (no public URL), and within the 10 seconds Twitch allows
//! it subscribes to [`TOPICS`] with the broadcaster's own sign-in (each costs 0).
//!
//! - **Keepalive:** Twitch sends a message at least every `keepalive_timeout_seconds`. A socket
//!   silent for longer than that is dead and gets replaced.
//! - **`session_reconnect`:** the new URL is opened and its welcome awaited before the old
//!   socket is let go, and whatever the old one still had is read first, so nothing falls in
//!   between. Subscriptions carry over.
//! - **Revocation:** the type and Twitch's reason go into `status`; the rest keep running.
//! - **Drops:** a new socket after a backoff (1 s, doubling to a minute), subscribing again.
//!   Twitch doesn't replay what happened in between, so [`EventSub::sessions`] ticks for the
//!   counts reader (#218) to read the counts again.
//!
//! It runs as its own supervised task on the async runtime: Helix calls go to the blocking
//! pool, a panic is caught and restarted, and nothing here can reach program output.
//!
//! What's kept is the model's fields only. No payload, token or viewer message is ever
//! logged: the log names the subscription type and Twitch's error text, nothing else.
//!
//! R19 (#213) decided the set: `channel.bits.use` instead of `channel.cheer` (never both, or
//! bits count twice); new subs only where `!is_gift`, since each gifted sub also arrives as
//! `channel.subscribe`; anonymity from `is_anonymous`; hype train v2. Since #254 a gifted
//! sub's `channel.subscribe` is kept as a `gifted` sub, so the hit list can show who got the
//! gift; the store links it to its gift and never counts it.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use castwright_core::ads::AdBreak;
use castwright_core::goals::{MAX_LABEL, MAX_PLATFORM_GOAL_ID, PlatformGoal, PlatformGoalUpdate};
use castwright_core::polls::{PollUpdate, Side};
use castwright_core::stream_events::{
    Amount, Kind, MAX_MESSAGE, MAX_NAME, MAX_PLATFORM_ID, Platform, Removal, Reward, StreamEvent,
    User,
};
use futures_util::StreamExt;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tracing::{debug, info, warn};

/// Twitch's EventSub WebSocket.
pub const WS_URL: &str = "wss://eventsub.wss.twitch.tv/ws";

/// What a subscription's condition names.
#[derive(Debug, Clone, Copy)]
enum Cond {
    Broadcaster,
    /// `channel.follow` v2 also wants a moderator: the broadcaster is one.
    BroadcasterAsModerator,
    /// Raids *to* the channel.
    ToBroadcaster,
    /// Raids *from* the channel.
    FromBroadcaster,
    /// Chat types read the channel's chat as a user: the broadcaster.
    BroadcasterAsUser,
}

/// One EventSub subscription type.
#[derive(Debug, Clone, Copy)]
pub struct Topic {
    pub name: &'static str,
    pub version: &'static str,
    cond: Cond,
}

const fn topic(name: &'static str, version: &'static str, cond: Cond) -> Topic {
    Topic {
        name,
        version,
        cond,
    }
}

/// What the engine subscribes to: types that become a [`StreamEvent`], a [`Removal`] or a
/// [`PlatformGoalUpdate`] (`channel.goal.*`, #279: goal state, not events). Not subscribed
/// (#259): `channel.hype_train.progress` (one per contribution would flood the hit list;
/// begin and end carry the level and total) and `stream.online`/`offline` (sessions follow
/// the engine's own go-live). The poll types (#443) need `channel:manage:polls`, and the ad
/// break type (#870) `channel:read:ads`; a sign-in from before them has them refused and the
/// rest carry on.
pub const TOPICS: &[Topic] = &[
    topic("channel.bits.use", "1", Cond::Broadcaster),
    topic("channel.subscribe", "1", Cond::Broadcaster),
    topic("channel.subscription.message", "1", Cond::Broadcaster),
    topic("channel.subscription.gift", "1", Cond::Broadcaster),
    topic("channel.follow", "2", Cond::BroadcasterAsModerator),
    topic("channel.raid", "1", Cond::ToBroadcaster),
    topic("channel.raid", "1", Cond::FromBroadcaster),
    topic(
        "channel.channel_points_custom_reward_redemption.add",
        "1",
        Cond::Broadcaster,
    ),
    topic("channel.hype_train.begin", "2", Cond::Broadcaster),
    topic("channel.hype_train.end", "2", Cond::Broadcaster),
    topic("channel.charity_campaign.donate", "1", Cond::Broadcaster),
    topic(
        "channel.chat.clear_user_messages",
        "1",
        Cond::BroadcasterAsUser,
    ),
    topic("channel.chat.message_delete", "1", Cond::BroadcasterAsUser),
    topic("channel.goal.begin", "1", Cond::Broadcaster),
    topic("channel.goal.progress", "1", Cond::Broadcaster),
    topic("channel.goal.end", "1", Cond::Broadcaster),
    topic("channel.poll.progress", "1", Cond::Broadcaster),
    topic("channel.poll.end", "1", Cond::Broadcaster),
    topic(AD_BREAK_TOPIC, "1", Cond::Broadcaster),
];

/// Twitch's ad break type (#870).
const AD_BREAK_TOPIC: &str = "channel.ad_break.begin";

/// A `channel.ad_break.begin` notification as the break: its length, start and whether Ads
/// Manager ran it. `None` for other types, or without a length.
pub fn to_ad_break(sub_type: &str, e: &Value) -> Option<AdBreak> {
    (sub_type == AD_BREAK_TOPIC)
        .then(|| AdBreak::from_event(e))
        .flatten()
}

/// The login a `channel.raid` notification says `broadcaster` raided. `None` for other types,
/// and for raids to the channel, which are events ([`to_event`]).
pub fn to_raid_out(sub_type: &str, broadcaster: &str, e: &Value) -> Option<String> {
    (sub_type == "channel.raid" && e["from_broadcaster_user_id"].as_str() == Some(broadcaster))
        .then(|| text(&e["to_broadcaster_user_login"]))
        .flatten()
}

/// Whether `t` is one of Twitch's poll types.
fn is_poll_topic(t: &str) -> bool {
    t.starts_with("channel.poll.")
}

/// A `channel.poll.progress` or `.end` notification as the poll's counts, in choice order
/// (`votes` is every way of voting added up). `None` for other types. An end comes twice,
/// `completed` or `terminated` and then `archived`, with the same counts: the second changes
/// nothing.
pub fn to_poll(sub_type: &str, e: &Value) -> Option<PollUpdate> {
    let closed = match sub_type {
        "channel.poll.progress" => false,
        "channel.poll.end" => true,
        _ => return None,
    };
    let id = text(&e["id"])?;
    Some(PollUpdate {
        platform: Side::Twitch,
        platform_id: clip(&id, MAX_PLATFORM_ID),
        counts: crate::twitch::poll_counts(e),
        closed,
    })
}

/// Whether `t` is one of Twitch's goal types.
fn is_goal_topic(t: &str) -> bool {
    t.starts_with("channel.goal.")
}

impl Topic {
    /// The `POST /eventsub/subscriptions` body for this type on `session`.
    pub fn body(&self, broadcaster: &str, session: &str) -> Value {
        let condition = match self.cond {
            Cond::Broadcaster => json!({ "broadcaster_user_id": broadcaster }),
            Cond::BroadcasterAsModerator => {
                json!({ "broadcaster_user_id": broadcaster, "moderator_user_id": broadcaster })
            }
            Cond::ToBroadcaster => json!({ "to_broadcaster_user_id": broadcaster }),
            Cond::FromBroadcaster => json!({ "from_broadcaster_user_id": broadcaster }),
            Cond::BroadcasterAsUser => {
                json!({ "broadcaster_user_id": broadcaster, "user_id": broadcaster })
            }
        };
        json!({
            "type": self.name,
            "version": self.version,
            "condition": condition,
            "transport": { "method": "websocket", "session_id": session },
        })
    }
}

// ---------- mapping ----------

fn clip(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn text(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

/// The user in `e` whose fields start with `prefix` (`user`, `from_broadcaster_user`).
fn user(e: &Value, prefix: &str, anonymous: bool) -> User {
    let f = |suffix: &str| text(&e[format!("{prefix}_{suffix}")]).map(|s| clip(&s, MAX_NAME));
    if anonymous {
        // Real anonymous gifts have null user fields; the mock fills in a placeholder. Neither
        // is anybody's.
        return User {
            anonymous: true,
            ..User::default()
        };
    }
    User {
        id: f("id"),
        login: f("login"),
        display: f("name").unwrap_or_default(),
        anonymous: false,
    }
}

/// `1000` → `Tier 1`.
fn tier(e: &Value) -> Option<String> {
    match e["tier"].as_str()? {
        "1000" => Some("Tier 1".into()),
        "2000" => Some("Tier 2".into()),
        "3000" => Some("Tier 3".into()),
        other => Some(clip(other, 20)),
    }
}

/// A sub's rough price in US cents, for goals and sorting.
fn tier_cents(e: &Value) -> u64 {
    match e["tier"].as_str() {
        Some("2000") => 999,
        Some("3000") => 2499,
        _ => 499,
    }
}

/// The viewer's text: a string, or a `{ "text": … }` message object.
fn message(v: &Value) -> Option<String> {
    text(v)
        .or_else(|| text(&v["text"]))
        .map(|s| clip(&s, MAX_MESSAGE))
}

/// `{ value, decimal_places, currency }` → micros.
fn money(a: &Value) -> Option<Amount> {
    let value = a["value"].as_u64()?;
    let places = a["decimal_places"].as_u64().unwrap_or(2) as u32;
    let micros = if places <= 6 {
        value.checked_mul(10u64.pow(6 - places))?
    } else {
        value / 10u64.checked_pow(places - 6)?
    };
    let currency = a["currency"].as_str()?.to_uppercase();
    (currency.len() == 3 && currency.bytes().all(|b| b.is_ascii_alphabetic()))
        .then_some(Amount::Money { micros, currency })
}

/// One EventSub notification as a [`StreamEvent`], or `None` for a type the engine doesn't
/// map. A gifted sub's own `channel.subscribe` is a `sub` with `gifted` set.
/// `message_id` is Twitch's, kept as `platform_id` so a redelivery is dropped by the store;
/// `at` is the message's timestamp.
pub fn to_event(sub_type: &str, message_id: &str, at: &str, e: &Value) -> Option<StreamEvent> {
    let mut ev = StreamEvent {
        id: 0,
        platform_id: Some(clip(message_id, MAX_PLATFORM_ID)).filter(|s| !s.is_empty()),
        at: at.to_owned(),
        platform: Platform::Twitch,
        kind: Kind::Follow,
        user: User::default(),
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
    };
    match sub_type {
        "channel.follow" => {
            ev.user = user(e, "user", false);
        }
        "channel.subscribe" => {
            ev.kind = Kind::Sub;
            ev.user = user(e, "user", false);
            ev.amount = Some(Amount::Subs {
                count: 1,
                tier: tier(e),
            });
            // A gifted sub names its recipient but not its gifter; the store links it to its
            // gift by timing (#254) and never counts it: the gift already does.
            if e["is_gift"].as_bool() == Some(true) {
                ev.gifted = true;
            } else {
                ev.usd_cents = Some(tier_cents(e));
            }
        }
        "channel.subscription.message" => {
            ev.kind = Kind::Resub;
            ev.user = user(e, "user", false);
            ev.amount = Some(Amount::Subs {
                count: 1,
                tier: tier(e),
            });
            ev.usd_cents = Some(tier_cents(e));
            ev.message = message(&e["message"]);
        }
        "channel.subscription.gift" => {
            let anonymous = e["is_anonymous"].as_bool() == Some(true);
            let count = e["total"]
                .as_u64()
                .unwrap_or(1)
                .clamp(1, u64::from(u32::MAX)) as u32;
            ev.kind = Kind::Gift;
            ev.user = user(e, "user", anonymous);
            ev.amount = Some(Amount::Subs {
                count,
                tier: tier(e),
            });
            ev.usd_cents = Some(tier_cents(e) * u64::from(count));
            // Twitch's all-time count for this gifter: null when anonymous, or when they hide it.
            ev.gifter_total = (!anonymous)
                .then(|| e["cumulative_total"].as_u64())
                .flatten();
        }
        "channel.bits.use" | "channel.cheer" => {
            let bits = e["bits"].as_u64()?;
            ev.kind = Kind::Cheer;
            ev.user = user(e, "user", e["is_anonymous"].as_bool() == Some(true));
            ev.amount = Some(Amount::Bits { bits });
            ev.usd_cents = Some(bits);
            ev.message = message(&e["message"]);
        }
        "channel.raid" => {
            ev.kind = Kind::Raid;
            ev.user = user(e, "from_broadcaster_user", false);
            ev.amount = Some(Amount::Viewers {
                viewers: e["viewers"].as_u64().unwrap_or(0),
            });
        }
        "channel.channel_points_custom_reward_redemption.add" => {
            ev.kind = Kind::Redemption;
            ev.user = user(e, "user", false);
            ev.message = message(&e["user_input"]);
            // Which reward, so an event rule can pick one (#683).
            let field = |k: &str| e["reward"][k].as_str().map(|s| clip(s, 100));
            let reward = Reward {
                id: field("id"),
                title: field("title"),
            };
            ev.reward = (reward != Reward::default()).then_some(reward);
        }
        "channel.hype_train.begin" | "channel.hype_train.end" => {
            ev.kind = Kind::HypeTrain;
            let ended = sub_type.ends_with(".end");
            ev.amount = match (e["level"].as_u64(), e["total"].as_u64()) {
                (Some(level), Some(total)) => Some(Amount::HypeTrain {
                    level: level.min(u64::from(u32::MAX)) as u32,
                    total,
                    goal: (!ended).then(|| e["goal"].as_u64()).flatten(),
                    ended,
                }),
                _ => None,
            };
        }
        "channel.charity_campaign.donate" => {
            let amount = money(&e["amount"])?;
            ev.kind = Kind::Charity;
            ev.user = user(e, "user", false);
            if let Amount::Money { micros, currency } = &amount
                && currency == "USD"
            {
                ev.usd_cents = Some(micros / 10_000);
            }
            ev.amount = Some(amount);
        }
        _ => return None,
    }
    Some(ev)
}

/// A moderator's chat removal as a [`Removal`]: `clear_user_messages` (a ban, a timeout, or
/// "clear chat" for one user) takes all of the user's events this stream off the overlays;
/// `message_delete` takes one message's text. `None` for other types, or without a user id.
pub fn to_removal(sub_type: &str, e: &Value) -> Option<Removal> {
    let message_id = match sub_type {
        "channel.chat.clear_user_messages" => None,
        "channel.chat.message_delete" => Some(clip(&text(&e["message_id"])?, MAX_PLATFORM_ID)),
        _ => return None,
    };
    let user = user(e, "target_user", false);
    user.id.as_ref()?;
    Some(Removal {
        platform: Platform::Twitch,
        user,
        message_id,
        event_id: None,
    })
}

/// One of Twitch's goals, from a `channel.goal.*` event or a `GET /helix/goals` row (the
/// same fields). `None` without a usable id or target.
pub fn twitch_goal(e: &Value) -> Option<PlatformGoal> {
    let id = format!("twitch-{}", text(&e["id"])?);
    let safe = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    if id.len() > MAX_PLATFORM_GOAL_ID || !id.bytes().all(safe) {
        return None;
    }
    let kind = clip(&text(&e["type"]).unwrap_or_default(), 40);
    Some(PlatformGoal {
        id,
        source: Platform::Twitch,
        unit: PlatformGoal::twitch_unit(&kind).into(),
        label: clip(
            e["description"].as_str().unwrap_or_default().trim(),
            MAX_LABEL,
        ),
        progress: e["current_amount"].as_u64().unwrap_or(0),
        target: e["target_amount"].as_u64().filter(|t| *t > 0)?,
        kind,
    })
}

/// A `channel.goal.*` notification as an update: begin and progress set the goal, end drops
/// it. `None` for other types.
pub fn to_goal(sub_type: &str, e: &Value) -> Option<PlatformGoalUpdate> {
    match sub_type {
        "channel.goal.begin" | "channel.goal.progress" => {
            twitch_goal(e).map(PlatformGoalUpdate::Set)
        }
        "channel.goal.end" => {
            let id = format!("twitch-{}", text(&e["id"])?);
            Some(PlatformGoalUpdate::End(clip(&id, MAX_PLATFORM_GOAL_ID)))
        }
        _ => None,
    }
}

// ---------- status ----------

/// What `status` says about the client, under `platforms.twitch.eventsub`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Status {
    /// `starting`, `waiting` (not signed in, or the sign-in lacks the event scopes),
    /// `connecting`, `live` or `offline`.
    pub state: &'static str,
    /// Why it's waiting or offline, or what Twitch last revoked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// The types Twitch accepted on the current socket.
    pub subscribed: Vec<&'static str>,
    /// Types Twitch refused, and why.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub failed: BTreeMap<&'static str, String>,
    /// Types Twitch revoked, and its reason (`authorization_revoked`, `user_removed`,
    /// `version_removed`).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub revoked: BTreeMap<String, String>,
    /// Notifications received.
    pub events: u64,
    /// `session_reconnect` moves (no gap).
    pub reconnects: u32,
    /// New sockets after a drop or a crash (events in between are lost).
    pub restarts: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_in_ms: Option<u64>,
}

/// Why a revocation happened, for whoever's at the desk.
fn revoked_because(status: &str) -> &'static str {
    match status {
        // The Twitch CLI's mock says `revoked`.
        "authorization_revoked" | "revoked" => {
            "the Twitch sign-in was revoked; sign in again with `castwright-engine twitch-login`"
        }
        "user_removed" => "the Twitch account no longer exists or was suspended",
        "moderator_removed" => "the channel no longer lets this sign-in moderate",
        "version_removed" => "Twitch retired this subscription version; Castwright needs an update",
        _ => "Twitch gave no known reason",
    }
}

/// A close code from Twitch, in words.
fn closed_because(code: CloseCode, reason: &str) -> String {
    let why = match u16::from(code) {
        4000 => "Twitch had an internal error",
        4001 => "Twitch says the client sent it a message",
        4002 => "a ping went unanswered",
        4003 => "the socket wasn't used (no subscription within 10 s)",
        4004 => "the reconnect took too long",
        4005 => "network timeout",
        4006 => "network error",
        4007 => "the reconnect URL was invalid",
        _ if reason.is_empty() => "Twitch closed the socket",
        _ => reason,
    };
    format!("{why} ({})", u16::from(code))
}

// ---------- the client ----------

/// What the client needs from the Twitch sign-in. The engine's is [`crate::stream_info::Platforms`];
/// tests point one at the Twitch CLI's mock.
pub trait Helix: Send + Sync + 'static {
    /// Whether events can be read: `Err` says why not (not signed in, missing scopes). Blocks.
    fn ready(&self) -> Result<(), String>;
    /// The signed-in channel's user id. Blocks.
    fn broadcaster(&self) -> Result<String, String>;
    /// Creates one subscription. Blocks.
    fn subscribe(&self, body: &Value) -> Result<(), String>;
    /// The channel's goals now (`GET /helix/goals`, its `data` rows), to seed from on each
    /// new socket (#279). `Err`: no seed, the goals already known stay. Blocks.
    fn goals(&self, _broadcaster: &str) -> Result<Vec<Value>, String> {
        Err("no Helix goals here".into())
    }
    /// Bumps on each new sign-in (#270): a waiting client looks again at once, and a running
    /// socket is replaced with one on the new sign-in. `None`: no such signal.
    fn sign_ins(&self) -> Option<watch::Receiver<u64>> {
        None
    }
}

impl Helix for crate::stream_info::Platforms {
    fn ready(&self) -> Result<(), String> {
        if crate::twitch::stored_client_id().is_none() {
            return Err("not signed in to Twitch (`castwright-engine twitch-login`)".into());
        }
        match self.check_twitch_events() {
            None => Err("couldn't sign in to Twitch; stream info says why".into()),
            Some(crate::twitch::EventAccess::Missing(m)) => {
                Err(crate::twitch::EventAccess::Missing(m)
                    .problem()
                    .unwrap_or_default())
            }
            // Ready, or Twitch didn't say: try, and let the subscriptions answer.
            Some(_) => Ok(()),
        }
    }

    fn broadcaster(&self) -> Result<String, String> {
        self.twitch_broadcaster()
    }

    fn subscribe(&self, body: &Value) -> Result<(), String> {
        self.twitch_subscribe(body)
    }

    fn goals(&self, broadcaster: &str) -> Result<Vec<Value>, String> {
        let r = self
            .twitch_helix_get("goals", &[("broadcaster_id", broadcaster)])
            .map_err(|e| e.to_string())?;
        Ok(r.body["data"].as_array().cloned().unwrap_or_default())
    }

    fn sign_ins(&self) -> Option<watch::Receiver<u64>> {
        Some(crate::stream_info::Platforms::sign_ins(self))
    }
}

/// Resolves when `rx` bumps; never without one (or once its sender is gone).
pub(crate) async fn signed_in(rx: &mut Option<watch::Receiver<u64>>) {
    match rx {
        Some(r) => {
            if r.changed().await.is_err() {
                *rx = None;
                std::future::pending::<()>().await;
            }
        }
        None => std::future::pending().await,
    }
}

/// Where the stream events go: the engine records them through the API.
pub type Sink = Arc<dyn Fn(StreamEvent) + Send + Sync>;
/// Where moderators' removals go: the engine applies them through the API.
pub type RemovalSink = Arc<dyn Fn(Removal) + Send + Sync>;
/// Where Twitch's goals go: the engine keeps them in the API (#279).
pub type GoalSink = Arc<dyn Fn(PlatformGoalUpdate) + Send + Sync>;
/// Where poll counts go: the engine adds them up in the API (#443).
pub type PollSink = Arc<dyn Fn(PollUpdate) + Send + Sync>;
/// Where ad breaks go: the engine's ad state in the API (#870).
pub type AdSink = Arc<dyn Fn(AdBreak) + Send + Sync>;
/// Hears the login this channel raided, once the raid went (#898).
pub type RaidOutSink = Arc<dyn Fn(&str) + Send + Sync>;

/// Timings. The defaults are Twitch's; tests shorten them.
#[derive(Debug, Clone)]
pub struct Config {
    pub ws_url: String,
    /// First wait after a drop; it doubles up to `backoff_max`.
    pub backoff: Duration,
    pub backoff_max: Duration,
    /// A socket that lasted this long resets the backoff.
    pub stable_after: Duration,
    /// How often to look again while not signed in (or missing scopes).
    pub wait_ready: Duration,
    /// How long to wait for a welcome.
    pub welcome_timeout: Duration,
    /// Allowed on top of Twitch's keepalive before a silent socket counts as dead.
    pub keepalive_grace: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            ws_url: WS_URL.into(),
            backoff: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            stable_after: Duration::from_secs(60),
            wait_ready: Duration::from_secs(60),
            welcome_timeout: Duration::from_secs(15),
            keepalive_grace: Duration::from_secs(5),
        }
    }
}

/// The client's handle: its status, and a counter of sessions.
#[derive(Clone)]
pub struct EventSub {
    status: Arc<Mutex<Status>>,
    sessions: Arc<watch::Sender<u64>>,
    removals: Arc<Mutex<Option<RemovalSink>>>,
    goals: Arc<Mutex<Option<GoalSink>>>,
    polls: Arc<Mutex<Option<PollSink>>>,
    ads: Arc<Mutex<Option<AdSink>>>,
    raids_out: Arc<Mutex<Option<RaidOutSink>>>,
}

impl Default for EventSub {
    fn default() -> Self {
        Self::new()
    }
}

impl EventSub {
    pub fn new() -> Self {
        Self {
            status: Arc::new(Mutex::new(Status {
                state: "starting",
                ..Status::default()
            })),
            sessions: Arc::new(watch::channel(0).0),
            removals: Arc::default(),
            goals: Arc::default(),
            polls: Arc::default(),
            ads: Arc::default(),
            raids_out: Arc::default(),
        }
    }

    /// Where ad breaks go, set before [`EventSub::spawn`]. Without one they're dropped.
    pub fn on_ad_breaks(&self, sink: AdSink) {
        *self.ads.lock().unwrap() = Some(sink);
    }

    /// Who hears this channel's raids go, set before [`EventSub::spawn`].
    pub fn on_raid_out(&self, sink: RaidOutSink) {
        *self.raids_out.lock().unwrap() = Some(sink);
    }

    /// Where poll counts go, set before [`EventSub::spawn`]. Without one they're dropped.
    pub fn on_polls(&self, sink: PollSink) {
        *self.polls.lock().unwrap() = Some(sink);
    }

    /// Where Twitch's goals go, set before [`EventSub::spawn`]. Without one they're dropped
    /// and `GET /helix/goals` isn't read.
    pub fn on_goals(&self, sink: GoalSink) {
        *self.goals.lock().unwrap() = Some(sink);
    }

    /// Where removals go, set before [`EventSub::spawn`]. Without one they're dropped.
    pub fn on_removal(&self, sink: RemovalSink) {
        *self.removals.lock().unwrap() = Some(sink);
    }

    pub fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }

    pub fn status_json(&self) -> Value {
        serde_json::to_value(self.status()).unwrap_or(Value::Null)
    }

    /// Bumps each time a socket has subscribed. Past the first, events since the last socket
    /// were lost: re-read the counts.
    pub fn sessions(&self) -> watch::Receiver<u64> {
        self.sessions.subscribe()
    }

    /// Runs the client until the runtime stops.
    pub fn spawn(
        &self,
        cfg: Config,
        helix: Arc<dyn Helix>,
        sink: Sink,
    ) -> tokio::task::JoinHandle<()> {
        let ctx = Arc::new(Ctx {
            cfg,
            helix,
            sink,
            removals: self.removals.lock().unwrap().clone(),
            goals: self.goals.lock().unwrap().clone(),
            polls: self.polls.lock().unwrap().clone(),
            ads: self.ads.lock().unwrap().clone(),
            raids_out: self.raids_out.lock().unwrap().clone(),
            broadcaster: Mutex::default(),
            status: self.status.clone(),
            sessions: self.sessions.clone(),
        });
        tokio::spawn(supervise(ctx))
    }
}

struct Ctx {
    cfg: Config,
    helix: Arc<dyn Helix>,
    sink: Sink,
    removals: Option<RemovalSink>,
    goals: Option<GoalSink>,
    polls: Option<PollSink>,
    ads: Option<AdSink>,
    raids_out: Option<RaidOutSink>,
    /// The signed-in channel's id, from the current socket's sign-in.
    broadcaster: Mutex<String>,
    status: Arc<Mutex<Status>>,
    sessions: Arc<watch::Sender<u64>>,
}

impl Ctx {
    fn set(&self, f: impl FnOnce(&mut Status)) {
        f(&mut self.status.lock().unwrap());
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(f)
        .await
        .unwrap_or_else(|e| Err(format!("the Twitch call crashed: {e}")))
}

/// Keeps a session going: waits for a sign-in that can read events, runs a session, and after
/// a drop or a crash starts another after a backoff.
async fn supervise(ctx: Arc<Ctx>) {
    let mut backoff = ctx.cfg.backoff;
    let mut sign_ins = ctx.helix.sign_ins();
    if let Some(r) = sign_ins.as_mut() {
        r.borrow_and_update();
    }
    loop {
        let helix = ctx.helix.clone();
        if let Err(why) = blocking(move || helix.ready()).await {
            debug!("Twitch events waiting: {why}");
            let wait = ctx.cfg.wait_ready;
            ctx.set(|s| {
                s.state = "waiting";
                s.message = Some(why);
                s.subscribed.clear();
                s.retry_in_ms = Some(wait.as_millis() as u64);
            });
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = signed_in(&mut sign_ins) => debug!("new Twitch sign-in; looking again"),
            }
            continue;
        }
        ctx.set(|s| {
            s.state = "connecting";
            s.retry_in_ms = None;
        });
        let started = Instant::now();
        // Its own task, so a panic ends up here as an error instead of taking the loop down.
        let mut running = tokio::spawn(session(ctx.clone()));
        let joined = tokio::select! {
            r = &mut running => Some(r),
            _ = signed_in(&mut sign_ins) => None,
        };
        let Some(joined) = joined else {
            // A new sign-in: start over on it straight away.
            running.abort();
            info!("new Twitch sign-in; reconnecting EventSub with it");
            ctx.set(|s| {
                s.state = "connecting";
                s.message = Some("signed in to Twitch again".into());
                s.subscribed.clear();
            });
            backoff = ctx.cfg.backoff;
            continue;
        };
        let why = match joined {
            Ok(Ok(())) => "the socket ended".to_string(),
            Ok(Err(e)) => e,
            Err(e) if e.is_panic() => "the EventSub client crashed".to_string(),
            Err(e) => e.to_string(),
        };
        if started.elapsed() >= ctx.cfg.stable_after {
            backoff = ctx.cfg.backoff;
        }
        warn!(
            retry_in = ?backoff,
            "Twitch events dropped: {why}; events until the next socket are lost"
        );
        ctx.set(|s| {
            s.state = "offline";
            s.message = Some(why);
            s.subscribed.clear();
            s.restarts += 1;
            s.retry_in_ms = Some(backoff.as_millis() as u64);
        });
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(ctx.cfg.backoff_max);
    }
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

enum Frame {
    Json(Value),
    Closed(String),
}

/// The next JSON message, waiting at most `wait`. Pings are answered by the socket itself.
async fn next(ws: &mut Ws, wait: Duration) -> Result<Frame, String> {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let msg = match tokio::time::timeout_at(deadline, ws.next()).await {
            Err(_) => {
                return Err(format!(
                    "no message from Twitch in {} s (keepalive missed)",
                    wait.as_secs()
                ));
            }
            Ok(None) => return Ok(Frame::Closed("the socket ended".into())),
            Ok(Some(Err(e))) => return Err(format!("Twitch socket: {e}")),
            Ok(Some(Ok(m))) => m,
        };
        match msg {
            Message::Text(t) => {
                if let Ok(v) = serde_json::from_str::<Value>(&t) {
                    return Ok(Frame::Json(v));
                }
            }
            Message::Close(c) => {
                return Ok(Frame::Closed(c.map_or_else(
                    || "Twitch closed the socket".into(),
                    |c| closed_because(c.code, &c.reason),
                )));
            }
            _ => {}
        }
    }
}

struct Welcome {
    id: String,
    keepalive: Duration,
}

/// Opens `url` and waits for its welcome.
async fn open(url: &str, wait: Duration) -> Result<(Ws, Welcome), String> {
    let (mut ws, _) = tokio::time::timeout(wait, tokio_tungstenite::connect_async(url))
        .await
        .map_err(|_| "Twitch didn't answer the socket in time".to_string())?
        .map_err(|e| format!("couldn't open the Twitch socket: {e}"))?;
    loop {
        match next(&mut ws, wait).await? {
            Frame::Closed(why) => return Err(why),
            Frame::Json(v) if v["metadata"]["message_type"] == "session_welcome" => {
                let s = &v["payload"]["session"];
                let id = s["id"]
                    .as_str()
                    .ok_or("Twitch's welcome had no session id")?
                    .to_string();
                let keepalive =
                    Duration::from_secs(s["keepalive_timeout_seconds"].as_u64().unwrap_or(10));
                return Ok((ws, Welcome { id, keepalive }));
            }
            Frame::Json(_) => {}
        }
    }
}

/// What a message asks of the session.
enum Then {
    Carry,
    Reconnect(String),
    AllRevoked(String),
}

/// One message from Twitch.
fn handle(ctx: &Ctx, v: &Value) -> Then {
    let meta = &v["metadata"];
    match meta["message_type"].as_str().unwrap_or_default() {
        "notification" => {
            let ty = meta["subscription_type"].as_str().unwrap_or_default();
            ctx.set(|s| s.events += 1);
            if is_poll_topic(ty) {
                match to_poll(ty, &v["payload"]["event"]) {
                    Some(u) => {
                        debug!(r#type = ty, "Twitch poll counts");
                        if let Some(sink) = &ctx.polls {
                            sink(u);
                        }
                    }
                    None => debug!(r#type = ty, "Twitch poll not kept"),
                }
                return Then::Carry;
            }
            if ty == AD_BREAK_TOPIC {
                match to_ad_break(ty, &v["payload"]["event"]) {
                    Some(b) => {
                        debug!(duration_s = b.duration_s, "Twitch ad break");
                        if let Some(sink) = &ctx.ads {
                            sink(b);
                        }
                    }
                    None => debug!(r#type = ty, "Twitch ad break not kept"),
                }
                return Then::Carry;
            }
            if is_goal_topic(ty) {
                match to_goal(ty, &v["payload"]["event"]) {
                    Some(u) => {
                        debug!(r#type = ty, "Twitch goal");
                        if let Some(sink) = &ctx.goals {
                            sink(u);
                        }
                    }
                    None => debug!(r#type = ty, "Twitch goal not kept"),
                }
                return Then::Carry;
            }
            if let Some(r) = to_removal(ty, &v["payload"]["event"]) {
                debug!(r#type = ty, "Twitch removal");
                if let Some(sink) = &ctx.removals {
                    sink(r);
                }
                return Then::Carry;
            }
            let me = ctx.broadcaster.lock().unwrap().clone();
            if let Some(login) = to_raid_out(ty, &me, &v["payload"]["event"]) {
                debug!("Twitch raid out");
                if let Some(sink) = &ctx.raids_out {
                    sink(&login);
                }
                return Then::Carry;
            }
            match to_event(
                ty,
                meta["message_id"].as_str().unwrap_or_default(),
                meta["message_timestamp"].as_str().unwrap_or_default(),
                &v["payload"]["event"],
            ) {
                Some(e) => {
                    debug!(r#type = ty, kind = ?e.kind, "Twitch event");
                    (ctx.sink)(e);
                }
                None => debug!(r#type = ty, "Twitch event not kept"),
            }
            Then::Carry
        }
        "session_reconnect" => match v["payload"]["session"]["reconnect_url"].as_str() {
            Some(url) => Then::Reconnect(url.to_string()),
            None => Then::Carry,
        },
        "revocation" => {
            let sub = &v["payload"]["subscription"];
            let ty = sub["type"].as_str().unwrap_or("?").to_string();
            let why = sub["status"].as_str().unwrap_or("?").to_string();
            warn!(r#type = %ty, status = %why, "Twitch revoked a subscription: {}", revoked_because(&why));
            let message = format!("Twitch revoked {ty}: {}", revoked_because(&why));
            let mut left = 0;
            ctx.set(|s| {
                s.subscribed.retain(|t| *t != ty);
                s.revoked.insert(ty, why);
                s.message = Some(message.clone());
                left = s.subscribed.len();
            });
            if left == 0 {
                Then::AllRevoked(message)
            } else {
                Then::Carry
            }
        }
        _ => Then::Carry,
    }
}

/// One socket: welcome, subscribe, then read until it drops. Moves to a new socket on
/// `session_reconnect` without ending.
async fn session(ctx: Arc<Ctx>) -> Result<(), String> {
    let (mut ws, welcome) = open(&ctx.cfg.ws_url, ctx.cfg.welcome_timeout).await?;
    let helix = ctx.helix.clone();
    let id = welcome.id.clone();
    let wants_goals = ctx.goals.is_some();
    let (broadcaster, accepted, failed, seed) = blocking(move || {
        let broadcaster = helix.broadcaster()?;
        let mut accepted = Vec::new();
        let mut failed = BTreeMap::new();
        for t in TOPICS {
            match helix.subscribe(&t.body(&broadcaster, &id)) {
                // Raids are subscribed to both ways, under one name.
                Ok(()) if accepted.contains(&t.name) => {}
                Ok(()) => accepted.push(t.name),
                Err(e) => {
                    failed.insert(t.name, e);
                }
            }
        }
        // Subscribed first, then read: a goal that moves in between arrives after the seed,
        // since nothing on the socket is read until this returns.
        let seed = (wants_goals && accepted.iter().any(|t| is_goal_topic(t)))
            .then(|| helix.goals(&broadcaster));
        Ok((broadcaster, accepted, failed, seed))
    })
    .await?;
    *ctx.broadcaster.lock().unwrap() = broadcaster;
    match seed {
        Some(Ok(rows)) => {
            let goals: Vec<_> = rows.iter().filter_map(twitch_goal).collect();
            debug!(goals = goals.len(), "Twitch goals read");
            if let Some(sink) = &ctx.goals {
                sink(PlatformGoalUpdate::Seed(Platform::Twitch, goals));
            }
        }
        Some(Err(e)) => warn!("couldn't read Twitch's goals: {e}"),
        None => {}
    }
    for (t, e) in &failed {
        warn!(r#type = t, "Twitch refused a subscription: {e}");
    }
    if accepted.is_empty() {
        return Err(match failed.values().next() {
            Some(e) => format!("Twitch took no subscriptions: {e}"),
            None => "nothing to subscribe to".into(),
        });
    }
    info!(
        subscribed = accepted.len(),
        refused = failed.len(),
        "Twitch events live"
    );
    ctx.set(|s| {
        for t in &accepted {
            s.revoked.remove(*t);
        }
        s.state = "live";
        s.message = None;
        s.subscribed = accepted;
        s.failed = failed;
        s.retry_in_ms = None;
    });
    ctx.sessions.send_modify(|n| *n += 1);

    let mut keepalive = welcome.keepalive;
    loop {
        let v = match next(&mut ws, keepalive + ctx.cfg.keepalive_grace).await? {
            Frame::Closed(why) => return Err(why),
            Frame::Json(v) => v,
        };
        match handle(&ctx, &v) {
            Then::Carry => {}
            Then::AllRevoked(why) => return Err(why),
            Then::Reconnect(url) => {
                let (new, w) = open(&url, ctx.cfg.welcome_timeout).await?;
                // Whatever the old socket still holds came before the new welcome: read it,
                // then let it go. The store drops anything that arrives twice.
                let mut old = std::mem::replace(&mut ws, new);
                while let Ok(Frame::Json(v)) = next(&mut old, Duration::from_millis(500)).await {
                    if let Then::AllRevoked(why) = handle(&ctx, &v) {
                        return Err(why);
                    }
                }
                drop(old);
                keepalive = w.keepalive;
                info!("Twitch moved the events socket");
                ctx.set(|s| s.reconnects += 1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: &str = "2026-12-06T08:51:07.256832Z";

    fn map(ty: &str, event: Value) -> Option<StreamEvent> {
        to_event(ty, "msg-1", AT, &event)
    }

    #[test]
    fn a_follow_keeps_the_user_and_nothing_else() {
        let e = map(
            "channel.follow",
            json!({"user_id": "59843052", "user_login": "testfromuser", "user_name": "TestFromUser",
                   "broadcaster_user_id": "1", "followed_at": AT}),
        )
        .unwrap();
        assert_eq!(e.kind, Kind::Follow);
        assert_eq!(e.platform, Platform::Twitch);
        assert_eq!(e.platform_id.as_deref(), Some("msg-1"));
        assert_eq!(e.at, AT);
        assert_eq!(e.user.id.as_deref(), Some("59843052"));
        assert_eq!(e.user.login.as_deref(), Some("testfromuser"));
        assert_eq!(e.user.display, "TestFromUser");
        assert_eq!((e.amount, e.message, e.usd_cents), (None, None, None));
    }

    #[test]
    fn a_gifted_subs_own_subscribe_is_a_gifted_sub_not_a_new_one() {
        let ev = json!({"user_id": "5678", "user_login": "a", "user_name": "A", "tier": "1000",
                        "is_gift": true});
        let e = map("channel.subscribe", ev).unwrap();
        assert_eq!(e.kind, Kind::Sub);
        assert!(
            e.gifted,
            "the store links it to its gift and never counts it"
        );
        assert_eq!((e.user.display.as_str(), e.usd_cents), ("A", None));
        assert_eq!(e.gift_platform_id, None, "Twitch never names the gift");
        assert_eq!(e.validate(), Ok(()));
        let ev = json!({"user_id": "5678", "user_login": "a", "user_name": "A", "tier": "2000",
                        "is_gift": false});
        let e = map("channel.subscribe", ev).unwrap();
        assert_eq!(e.kind, Kind::Sub);
        assert_eq!(
            e.amount,
            Some(Amount::Subs {
                count: 1,
                tier: Some("Tier 2".into())
            })
        );
        assert_eq!(e.usd_cents, Some(999));
        assert!(!e.gifted);
    }

    #[test]
    fn a_gift_and_its_recipients_land_linked_in_the_store() {
        use castwright_core::stream_events::{Recorded, Store};
        let dir = std::env::temp_dir().join(format!("cw-eventsub-gift-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut store = Store::open(&dir).unwrap();
        store.open_session(1).unwrap();
        let mut record = |ty: &str, id: &str, at: &str, e: Value| match store
            .record(to_event(ty, id, at, &e).unwrap())
            .unwrap()
        {
            Recorded::New(e) => *e,
            Recorded::Duplicate => panic!("{id} twice"),
        };
        let gift = record(
            "channel.subscription.gift",
            "m-gift",
            "2026-12-06T08:51:07.1Z",
            json!({"user_id": "9", "user_login": "gifter", "user_name": "Gifter",
                   "tier": "1000", "total": 3, "is_anonymous": false}),
        );
        let sub = |n: u32| {
            json!({"user_id": format!("{n}"), "user_login": format!("r{n}"),
                   "user_name": format!("R{n}"), "tier": "1000", "is_gift": true})
        };
        let linked: Vec<_> = (1..=3)
            .map(|n| {
                let at = format!("2026-12-06T08:51:{:02}.5Z", 7 + n);
                record("channel.subscribe", &format!("m-{n}"), &at, sub(n)).gift_of
            })
            .collect();
        assert_eq!(linked, [Some(gift.id); 3]);
        // A gifted sub a minute later belongs to no gift here: its own row.
        let stray = record(
            "channel.subscribe",
            "m-stray",
            "2026-12-06T08:52:30Z",
            sub(4),
        );
        assert_eq!(stray.gift_of, None);
        let t = &store.session().unwrap().totals;
        assert_eq!((t.gifts, t.counts.get(&Kind::Sub)), (3, None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_resub_carries_its_message_text_only() {
        let e = map(
            "channel.subscription.message",
            json!({"user_id": "1", "user_login": "a", "user_name": "A", "tier": "1000",
                   "message": {"text": "Hello twitchdevLeek", "emotes": [{"begin": 6, "end": 18}]},
                   "cumulative_months": 80}),
        )
        .unwrap();
        assert_eq!(e.kind, Kind::Resub);
        assert_eq!(e.message.as_deref(), Some("Hello twitchdevLeek"));
    }

    #[test]
    fn a_named_gift_feeds_cumulative_total_and_an_anonymous_one_hides_everything() {
        let e = map(
            "channel.subscription.gift",
            json!({"user_id": "9", "user_login": "gifter", "user_name": "Gifter", "tier": "1000",
                   "total": 5, "is_anonymous": false, "cumulative_total": 284}),
        )
        .unwrap();
        assert_eq!(e.kind, Kind::Gift);
        assert_eq!(e.gifter_total, Some(284));
        assert_eq!(
            e.amount,
            Some(Amount::Subs {
                count: 5,
                tier: Some("Tier 1".into())
            })
        );
        assert_eq!(e.usd_cents, Some(5 * 499));
        assert_eq!(e.user.shown(), "Gifter");

        // The mock's placeholder user on an anonymous gift.
        let e = map(
            "channel.subscription.gift",
            json!({"user_id": "274598607", "user_login": "ananonymousgifter",
                   "user_name": "ananonymousgifter", "tier": "1000", "total": 3,
                   "is_anonymous": true, "cumulative_total": null}),
        )
        .unwrap();
        assert!(e.user.anonymous);
        assert_eq!(e.user.id, None);
        assert_eq!(e.user.shown(), "Anonymous");
        assert_eq!(e.gifter_total, None);

        // Twitch's real anonymous gift: null user fields.
        let e = map(
            "channel.subscription.gift",
            json!({"user_id": null, "user_login": null, "user_name": null, "tier": "1000",
                   "total": 1, "is_anonymous": true, "cumulative_total": null}),
        )
        .unwrap();
        assert!(e.user.anonymous);
    }

    #[test]
    fn bits_use_is_a_cheer_power_ups_included() {
        // From the docs: the CLI can't mock channel.bits.use.
        let e = map(
            "channel.bits.use",
            json!({"broadcaster_user_id": "1337", "user_id": "141981764", "user_login": "twitchdev",
                   "user_name": "TwitchDev", "bits": 2, "type": "cheer", "power_up": null,
                   "message": {"text": "cheer1 hi cheer1", "fragments": []}}),
        )
        .unwrap();
        assert_eq!(e.kind, Kind::Cheer);
        assert_eq!(e.amount, Some(Amount::Bits { bits: 2 }));
        assert_eq!(e.usd_cents, Some(2));
        assert_eq!(e.message.as_deref(), Some("cheer1 hi cheer1"));

        let e = map(
            "channel.bits.use",
            json!({"user_id": "1", "user_login": "a", "user_name": "A", "bits": 50,
                   "type": "power_up", "message": null,
                   "power_up": {"type": "celebration", "emote": null, "message_effect_id": "cosmic-abyss"}}),
        )
        .unwrap();
        assert_eq!(e.amount, Some(Amount::Bits { bits: 50 }));
        assert_eq!(e.message, None);
    }

    #[test]
    fn a_raid_is_from_the_raider_with_its_viewers() {
        let e = map(
            "channel.raid",
            json!({"to_broadcaster_user_id": "1", "from_broadcaster_user_id": "73952249",
                   "from_broadcaster_user_login": "raider", "from_broadcaster_user_name": "Raider",
                   "viewers": 11303}),
        )
        .unwrap();
        assert_eq!(e.kind, Kind::Raid);
        assert_eq!(e.user.display, "Raider");
        assert_eq!(e.amount, Some(Amount::Viewers { viewers: 11303 }));
    }

    #[test]
    fn redemptions_hype_trains_and_charity() {
        let e = map(
            "channel.channel_points_custom_reward_redemption.add",
            json!({"user_id": "6", "user_login": "a", "user_name": "A",
                   "user_input": "Test Input From CLI",
                   "reward": {"id": "92af127c-7326-4483-a52b-b0da0be61c01", "title": "Hydrate"}}),
        )
        .unwrap();
        assert_eq!(e.kind, Kind::Redemption);
        assert_eq!(e.message.as_deref(), Some("Test Input From CLI"));
        let reward = e.reward.unwrap();
        assert_eq!(
            reward.id.as_deref(),
            Some("92af127c-7326-4483-a52b-b0da0be61c01")
        );
        assert_eq!(reward.title.as_deref(), Some("Hydrate"));

        // v2, from the docs.
        let e = map(
            "channel.hype_train.begin",
            json!({"id": "1b0AsbInCHZW2SQFQkCzqN07Ib2", "broadcaster_user_id": "1337",
                   "total": 137, "progress": 137, "goal": 500, "level": 2, "type": "regular",
                   "top_contributions": [{"user_id": "123", "user_login": "pogchamp",
                                          "user_name": "PogChamp", "type": "bits", "total": 50}]}),
        )
        .unwrap();
        assert_eq!(e.kind, Kind::HypeTrain);
        assert_eq!(e.user, User::default());
        assert_eq!(
            e.amount,
            Some(Amount::HypeTrain {
                level: 2,
                total: 137,
                goal: Some(500),
                ended: false
            })
        );
        e.validate().unwrap();
        let e = map(
            "channel.hype_train.end",
            json!({"id": "1b0AsbInCHZW2SQFQkCzqN07Ib2", "broadcaster_user_id": "1337",
                   "level": 4, "total": 2137, "type": "regular",
                   "ended_at": AT, "cooldown_ends_at": AT}),
        )
        .unwrap();
        assert_eq!(
            e.amount,
            Some(Amount::HypeTrain {
                level: 4,
                total: 2137,
                goal: None,
                ended: true
            })
        );
        // No level or total (an older payload): still a hype train, without the detail.
        let e = map("channel.hype_train.begin", json!({"id": "x"})).unwrap();
        assert_eq!(e.amount, None);

        let e = map(
            "channel.charity_campaign.donate",
            json!({"user_id": "4", "user_login": "a", "user_name": "A",
                   "amount": {"value": 10000, "decimal_places": 2, "currency": "USD"}}),
        )
        .unwrap();
        assert_eq!(e.kind, Kind::Charity);
        assert_eq!(
            e.amount,
            Some(Amount::Money {
                micros: 100_000_000,
                currency: "USD".into()
            })
        );
        assert_eq!(e.usd_cents, Some(10_000));
        let e = map(
            "channel.charity_campaign.donate",
            json!({"user_id": "4", "user_name": "A",
                   "amount": {"value": 500, "decimal_places": 0, "currency": "jpy"}}),
        )
        .unwrap();
        assert_eq!(
            e.amount,
            Some(Amount::Money {
                micros: 500_000_000,
                currency: "JPY".into()
            })
        );
        assert_eq!(e.usd_cents, None);
    }

    #[test]
    fn every_mapped_event_passes_the_models_own_checks_and_oversized_text_is_clipped() {
        let long = "x".repeat(5000);
        let e = map(
            "channel.subscription.message",
            json!({"user_id": long, "user_login": long, "user_name": long, "tier": "1000",
                   "message": {"text": long}}),
        )
        .unwrap();
        e.validate().unwrap();
        assert_eq!(e.message.unwrap().chars().count(), MAX_MESSAGE);
    }

    #[test]
    fn unknown_types_and_broken_amounts_are_dropped() {
        assert_eq!(map("channel.ban", json!({"user_id": "1"})), None);
        assert_eq!(map("channel.bits.use", json!({"user_id": "1"})), None);
        assert_eq!(
            map(
                "channel.charity_campaign.donate",
                json!({"amount": {"value": 1, "currency": "dollars"}})
            ),
            None
        );
    }

    #[test]
    fn every_topic_maps_and_raids_and_follows_have_their_own_conditions() {
        let sample = json!({"user_id": "1", "user_name": "A", "bits": 1, "viewers": 1,
                            "amount": {"value": 1, "decimal_places": 2, "currency": "USD"}});
        let removal = json!({"target_user_id": "1", "message_id": "m"});
        let goal = json!({"id": "g", "type": "follow", "current_amount": 1, "target_amount": 2});
        let poll = json!({"id": "p", "choices": [{"id": "a", "votes": 1}]});
        for t in TOPICS {
            assert!(
                map(t.name, sample.clone()).is_some()
                    || to_removal(t.name, &removal).is_some()
                    || to_goal(t.name, &goal).is_some()
                    || to_poll(t.name, &poll).is_some()
                    || to_ad_break(t.name, &json!({"duration_seconds": 30})).is_some(),
                "{}",
                t.name
            );
        }
        assert!(
            !TOPICS.iter().any(|t| t.name == "channel.cheer"),
            "bits.use and cheer would count bits twice"
        );
        let raid = TOPICS.iter().find(|t| t.name == "channel.raid").unwrap();
        assert_eq!(
            raid.body("42", "s1")["condition"],
            json!({"to_broadcaster_user_id": "42"})
        );
        let out = TOPICS.iter().rfind(|t| t.name == "channel.raid").unwrap();
        assert_eq!(
            out.body("42", "s1")["condition"],
            json!({"from_broadcaster_user_id": "42"})
        );
        let follow = TOPICS.iter().find(|t| t.name == "channel.follow").unwrap();
        let b = follow.body("42", "s1");
        assert_eq!(
            b["condition"],
            json!({"broadcaster_user_id": "42", "moderator_user_id": "42"})
        );
        assert_eq!(
            b["transport"],
            json!({"method": "websocket", "session_id": "s1"})
        );
        assert_eq!(b["version"], "2");
    }

    #[test]
    fn chat_removals_name_the_target_and_nothing_else() {
        let target = json!({"broadcaster_user_id": "1", "broadcaster_user_login": "me",
                            "target_user_id": "7734", "target_user_login": "troll",
                            "target_user_name": "Troll"});
        let r = to_removal("channel.chat.clear_user_messages", &target).unwrap();
        assert_eq!(r.platform, Platform::Twitch);
        assert_eq!(r.user.id.as_deref(), Some("7734"));
        assert_eq!(r.user.login.as_deref(), Some("troll"));
        assert_eq!(r.message_id, None);

        let mut one = target.clone();
        one["message_id"] = "ab24e0b0-2260-4bac-94e4-05eedd4ecd0e".into();
        let r = to_removal("channel.chat.message_delete", &one).unwrap();
        assert_eq!(
            r.message_id.as_deref(),
            Some("ab24e0b0-2260-4bac-94e4-05eedd4ecd0e")
        );
        // A delete without its message id, or a removal without a user id, is nobody's.
        assert_eq!(to_removal("channel.chat.message_delete", &target), None);
        assert_eq!(
            to_removal(
                "channel.chat.clear_user_messages",
                &json!({"target_user_name": "Troll"})
            ),
            None
        );
        // Removals aren't events, and events aren't removals.
        assert_eq!(
            map("channel.chat.clear_user_messages", target.clone()),
            None
        );
        assert_eq!(to_removal("channel.follow", &target), None);
        let chat = TOPICS
            .iter()
            .find(|t| t.name == "channel.chat.message_delete")
            .unwrap();
        assert_eq!(
            chat.body("42", "s1")["condition"],
            json!({"broadcaster_user_id": "42", "user_id": "42"})
        );
    }

    #[test]
    fn twitch_goals_map_from_events_and_helix_rows() {
        // channel.goal.progress v1, from the docs.
        let progress = json!({"id": "12345-cool-event", "broadcaster_user_id": "141981764",
            "type": "subscription", "description": "Help me get partner!",
            "current_amount": 120, "target_amount": 220, "started_at": AT});
        let Some(PlatformGoalUpdate::Set(g)) = to_goal("channel.goal.progress", &progress) else {
            panic!()
        };
        assert_eq!(
            g,
            PlatformGoal {
                id: "twitch-12345-cool-event".into(),
                source: Platform::Twitch,
                kind: "subscription".into(),
                label: "Help me get partner!".into(),
                unit: "points".into(),
                progress: 120,
                target: 220,
            }
        );
        assert_eq!(
            to_goal("channel.goal.begin", &progress),
            Some(PlatformGoalUpdate::Set(g))
        );
        let mut end = progress.clone();
        end["is_achieved"] = false.into();
        assert_eq!(
            to_goal("channel.goal.end", &end),
            Some(PlatformGoalUpdate::End("twitch-12345-cool-event".into()))
        );
        // A Get Creator Goals row: the same fields, `created_at` instead.
        let row = json!({"id": "1woowvbkiNv8BRxEWSqmQz6Zk92", "broadcaster_id": "141981764",
            "type": "new_cheerer", "description": "", "current_amount": 3,
            "target_amount": 10, "created_at": AT});
        let g = twitch_goal(&row).unwrap();
        assert_eq!((g.unit.as_str(), g.label.as_str()), ("cheerers", ""));
        // No id, no target, or an id that couldn't go in a URL: nothing.
        assert_eq!(
            twitch_goal(&json!({"type": "follow", "target_amount": 5})),
            None
        );
        assert_eq!(twitch_goal(&json!({"id": "a", "type": "follow"})), None);
        assert_eq!(
            twitch_goal(&json!({"id": "a b/c", "type": "follow", "target_amount": 5})),
            None
        );
        // Goals aren't events.
        assert_eq!(map("channel.goal.begin", progress), None);
    }

    #[test]
    fn close_codes_and_revocations_read_as_words() {
        assert_eq!(
            closed_because(CloseCode::from(4003), ""),
            "the socket wasn't used (no subscription within 10 s) (4003)"
        );
        assert!(revoked_because("authorization_revoked").contains("twitch-login"));
        assert_eq!(
            revoked_because("revoked"),
            revoked_because("authorization_revoked")
        );
    }
}
