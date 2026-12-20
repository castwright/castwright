// SPDX-License-Identifier: AGPL-3.0-or-later
//! Goals (Phase 2d, #224): progress bars across both platforms, counted from the stream
//! events the [`Store`] holds.
//!
//! A goal is a **preset** (what counts and how much), a **target**, a **window** (this stream,
//! or until someone resets it) and an optional **label**. Several can be defined, and any
//! number can be on air: each overlay shows one, by id.
//!
//! Presets, picked from a list rather than written by hand:
//! - **Subs + members** (`subs`): new and gifted Twitch subs, weighted by tier like Twitch's sub
//!   points (Tier 1 = 1, Tier 2 = 2, Tier 3 = 6), plus new and gifted YouTube memberships (1
//!   each). Resubs and milestones don't count: they aren't new.
//! - **Support** (`support`), in US cents: bits at a cent each, Super Chats, Super Stickers and
//!   tips (`donation`). US dollars count as they are; other currencies go through the rate
//!   table in the config (`[goals.rates]`, US dollars per unit, kept by hand: there's no FX
//!   service). A currency with no rate counts nothing, and the goal lists it in `unpriced`.
//!   Charity donations aren't support for the stream, so they're left out (a custom goal can
//!   take them).
//! - **Followers** (`followers`): follows.
//! - **Gifts** (`gifts`): gifted subs and gifted memberships, one per gift, as the leaderboard
//!   counts them.
//! - **Custom** (`custom`): chosen kinds, each with a whole-number weight. A kind's unit is its
//!   count for subs, gifts and memberships, its bits for cheers, its US cents for money, and
//!   one per event for follows, raids and redemptions. `tier_points` weights Twitch subs and
//!   gifts by tier as the `subs` preset does. Hype trains can't be chosen: their bits and subs
//!   already arrive as their own events.
//!
//! Counting rules, the same as the totals':
//! - **Test events never count.** The API tells overlays what a test event would have added
//!   (`goals.test`), so a bar can be tried on air without moving the real number.
//! - **Removals don't take progress back.** A moderator's removal (#259) takes a user off the
//!   overlays, but their bits, money and gifts were real, and a bar going backwards on air
//!   looks broken. So a removed user's events keep counting, as they do in the totals.
//! - Redeliveries are already dropped by the store.
//! - **Gift recipients never count** (#254): a gifted `sub` or `member` (`gifted: true`) is
//!   already in its `gift` or `member_gift`, so it adds nothing, in any preset.
//!
//! **Windows.** A goal counts the events after a point, an engine event id (ids only grow,
//! across sessions and restarts). A `stream` goal starts again at each stream's end; an
//! `until_reset` goal adds each stream's progress to a carried total when the stream ends,
//! and only `goals.reset` takes it back to zero. Carrying moves the point too, so a stream
//! is never counted twice, even if the engine stops between carrying it and closing it.
//! Changing what a goal counts (its preset, weights or tier points) starts it over; changing
//! its target, label or window keeps its progress.
//!
//! Goals are kept in a JSON file beside the stream events (`goals.json`), written whole on
//! every change.
//!
//! **Platform goals** (#279). Twitch's own goals, the ones set in its Creator Dashboard, are
//! [`PlatformGoal`]s: read-only, kept in memory as Twitch last reported them, never counted
//! here. Their ids start with the platform (`twitch-…`), which Castwright's own goals can't.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::stream_events::{Amount, Kind, Platform, Store, StreamEvent};

/// The most goals that can be defined.
pub const MAX_GOALS: usize = 32;
/// The longest label.
pub const MAX_LABEL: usize = 60;
/// The longest id.
pub const MAX_ID: usize = 32;
/// The biggest target (ten billion dollars in cents).
pub const MAX_TARGET: u64 = 1_000_000_000_000;
/// The biggest custom weight.
pub const MAX_WEIGHT: u64 = 1_000_000;

/// What a goal counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Preset {
    Subs,
    Support,
    Followers,
    Gifts,
    Custom,
}

impl Preset {
    pub const ALL: [Preset; 5] = [
        Preset::Subs,
        Preset::Support,
        Preset::Followers,
        Preset::Gifts,
        Preset::Custom,
    ];

    /// What a picker shows.
    pub fn label(self) -> &'static str {
        match self {
            Preset::Subs => "Subs + members",
            Preset::Support => "Support ($)",
            Preset::Followers => "Followers",
            Preset::Gifts => "Gifts",
            Preset::Custom => "Custom",
        }
    }

    /// What the progress and target are in.
    pub fn unit(self) -> &'static str {
        match self {
            Preset::Subs | Preset::Custom => "points",
            Preset::Support => "usd_cents",
            Preset::Followers => "follows",
            Preset::Gifts => "gifts",
        }
    }

    pub fn help(self) -> &'static str {
        match self {
            Preset::Subs => {
                "New and gifted Twitch subs (Tier 1 = 1, Tier 2 = 2, Tier 3 = 6) and new and \
                 gifted YouTube memberships (1 each)."
            }
            Preset::Support => {
                "Bits (a cent each), Super Chats, Super Stickers and tips, in US cents. Other \
                 currencies use the config's [goals.rates]."
            }
            Preset::Followers => "Follows.",
            Preset::Gifts => "Gifted subs and gifted memberships, one per gift.",
            Preset::Custom => "Chosen kinds, each with a weight.",
        }
    }
}

/// How long a goal counts for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Window {
    /// This stream: back to zero when it ends.
    #[default]
    Stream,
    /// Across streams, until `goals.reset`.
    UntilReset,
}

/// One kind in a custom goal, and what each of its units is worth.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Weight {
    pub kind: Kind,
    pub weight: u64,
}

/// What `goals.set` takes: what a goal counts and how far it has to go.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalSpec {
    /// Given to replace that goal; left out, a new goal gets one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub preset: Preset,
    pub target: u64,
    #[serde(default)]
    pub window: Window,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Custom goals only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub weights: Vec<Weight>,
    /// Custom goals only: Twitch subs and gifts count tier points.
    #[serde(default, skip_serializing_if = "is_false")]
    pub tier_points: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl GoalSpec {
    /// What counts, and how much: the kind's weight, and whether Twitch tiers multiply it.
    fn weight(&self, kind: Kind) -> Option<(u64, bool)> {
        use Kind::*;
        match self.preset {
            Preset::Subs => match kind {
                Sub | Gift => Some((1, true)),
                Member | MemberGift => Some((1, false)),
                _ => None,
            },
            Preset::Support => {
                matches!(kind, Cheer | SuperChat | SuperSticker | Donation).then_some((1, false))
            }
            Preset::Followers => (kind == Follow).then_some((1, false)),
            Preset::Gifts => kind.is_gift().then_some((1, false)),
            Preset::Custom => self.weights.iter().find(|w| w.kind == kind).map(|w| {
                (
                    w.weight,
                    self.tier_points && matches!(kind, Sub | Resub | Gift),
                )
            }),
        }
    }

    /// Checks and tidies a spec (the label trimmed, an empty one dropped). Says what's wrong.
    fn checked(mut self) -> Result<Self, GoalError> {
        let bad = |m: String| Err(GoalError::Invalid(m));
        if let Some(id) = &self.id
            && (id.is_empty()
                || id.len() > MAX_ID
                || !id.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_'
                }))
        {
            return bad(format!(
                "a goal id is 1 to {MAX_ID} of a-z, 0-9, - and _, not `{id}`"
            ));
        }
        if let Some(id) = &self.id
            && platform_goal(id).is_some()
        {
            return bad(format!(
                "`{id}` is a Twitch goal: set it on Twitch, not in Castwright"
            ));
        }
        if !(1..=MAX_TARGET).contains(&self.target) {
            return bad(format!("`target` is from 1 to {MAX_TARGET}"));
        }
        self.label = self
            .label
            .map(|l| l.trim().to_owned())
            .filter(|l| !l.is_empty());
        if let Some(l) = &self.label {
            if l.chars().count() > MAX_LABEL {
                return bad(format!("`label` is at most {MAX_LABEL} characters"));
            }
            if l.chars().any(char::is_control) {
                return bad("`label` can't hold control characters".into());
            }
        }
        if self.preset != Preset::Custom {
            if !self.weights.is_empty() || self.tier_points {
                return bad("`weights` and `tier_points` are for custom goals only".into());
            }
            return Ok(self);
        }
        if self.weights.is_empty() {
            return bad("a custom goal needs at least one kind in `weights`".into());
        }
        let mut seen = BTreeSet::new();
        for w in &self.weights {
            if w.kind == Kind::HypeTrain {
                return bad(
                    "hype trains can't be weighted: their bits and subs count as themselves".into(),
                );
            }
            if !(1..=MAX_WEIGHT).contains(&w.weight) {
                return bad(format!("a weight is from 1 to {MAX_WEIGHT}"));
            }
            if !seen.insert(w.kind) {
                return bad("each kind goes in `weights` once".into());
            }
        }
        Ok(self)
    }

    /// Whether `other` counts the same things (so progress can carry over).
    fn counts_like(&self, other: &GoalSpec) -> bool {
        self.preset == other.preset
            && self.weights == other.weights
            && self.tier_points == other.tier_points
    }
}

/// Twitch sub points for a tier: Tier 1 = 1, Tier 2 = 2, Tier 3 = 6.
fn tier_points(tier: Option<&str>) -> u64 {
    match tier {
        Some("Tier 2") => 2,
        Some("Tier 3") => 6,
        _ => 1,
    }
}

/// US dollars per unit of each currency, from the config's `[goals.rates]`. Kept by hand.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Rates(BTreeMap<String, f64>);

impl Rates {
    /// From the config's top-level tables: `[goals.rates]` with `EUR = 1.08` and so on.
    /// Returns the rates it could read and a line for each it couldn't.
    pub fn from_config(extra: &toml::Table) -> (Self, Vec<String>) {
        let mut rates = BTreeMap::new();
        let mut problems = Vec::new();
        let Some(table) = extra
            .get("goals")
            .and_then(|g| g.get("rates"))
            .and_then(toml::Value::as_table)
        else {
            return (Self(rates), problems);
        };
        for (code, v) in table {
            let rate = v.as_float().or_else(|| v.as_integer().map(|i| i as f64));
            let code_ok = code.len() == 3 && code.bytes().all(|b| b.is_ascii_alphabetic());
            match rate {
                Some(r) if code_ok && r.is_finite() && r > 0.0 => {
                    rates.insert(code.to_uppercase(), r);
                }
                _ => problems.push(format!(
                    "[goals.rates] {code}: a three-letter currency code and a positive number \
                     of US dollars"
                )),
            }
        }
        (Self(rates), problems)
    }

    pub fn new(rates: impl IntoIterator<Item = (String, f64)>) -> Self {
        Self(
            rates
                .into_iter()
                .map(|(c, r)| (c.to_uppercase(), r))
                .collect(),
        )
    }

    /// `micros` of `currency` in US cents, or `None` with no rate for it.
    pub fn usd_cents(&self, micros: u64, currency: &str) -> Option<u64> {
        let code = currency.to_uppercase();
        if code == "USD" {
            return Some(micros / 10_000);
        }
        let rate = self.0.get(&code)?;
        Some((micros as f64 * rate / 10_000.0).round() as u64)
    }
}

/// What one event adds to a goal, and a currency it couldn't price.
fn worth(spec: &GoalSpec, e: &StreamEvent, rates: &Rates) -> (u64, Option<String>) {
    // A gifted sub or membership's recipient: the gift already counted it.
    if e.gifted {
        return (0, None);
    }
    let Some((weight, tiers)) = spec.weight(e.kind) else {
        return (0, None);
    };
    let (units, unpriced) = match &e.amount {
        Some(Amount::Subs { count, tier }) => {
            let points = if tiers && e.platform == Platform::Twitch {
                tier_points(tier.as_deref())
            } else {
                1
            };
            (u64::from(*count) * points, None)
        }
        Some(Amount::Bits { bits }) => (*bits, None),
        Some(Amount::Money { micros, currency }) => match rates.usd_cents(*micros, currency) {
            Some(cents) => (cents, None),
            None => (0, Some(currency.to_uppercase())),
        },
        // A raid, a follow, a redemption, or a sub with no amount: one each.
        Some(Amount::Viewers { .. }) | None => match e.kind {
            Kind::Cheer
            | Kind::SuperChat
            | Kind::SuperSticker
            | Kind::Donation
            | Kind::Charity
            | Kind::Purchase => (0, None),
            _ => (1, None),
        },
        Some(Amount::HypeTrain { .. }) => (0, None),
    };
    (units.saturating_mul(weight), unpriced)
}

/// A goal as kept on disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Goal {
    #[serde(flatten)]
    spec: GoalSpec,
    /// Progress carried from streams that ended (`until_reset` only).
    #[serde(default)]
    carried: u64,
    /// Events with a larger id count.
    #[serde(default)]
    since: u64,
    /// When it last started from zero (made, reset, changed what it counts, or a `stream`
    /// goal's stream ended), in milliseconds since the Unix epoch.
    #[serde(default)]
    started_ms: u64,
}

impl Goal {
    fn id(&self) -> &str {
        self.spec.id.as_deref().unwrap_or_default()
    }

    /// What the open session adds, and the currencies it couldn't price.
    fn session_progress(&self, store: &Store, rates: &Rates) -> (u64, BTreeSet<String>) {
        let mut total = 0u64;
        let mut unpriced = BTreeSet::new();
        for e in store
            .session()
            .into_iter()
            .flat_map(|s| &s.events)
            .filter(|e| !e.test && !e.refund && e.id > self.since)
        {
            let (n, missing) = worth(&self.spec, e, rates);
            total = total.saturating_add(n);
            unpriced.extend(missing);
        }
        (total, unpriced)
    }

    fn restart(&mut self, store: &Store, now_ms: u64) {
        self.carried = 0;
        self.since = store.last_id();
        self.started_ms = now_ms;
    }
}

/// A goal as the API shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GoalView {
    #[serde(flatten)]
    pub spec: GoalSpec,
    /// What the progress and target are in: `points`, `usd_cents`, `follows` or `gifts`.
    pub unit: &'static str,
    pub progress: u64,
    pub started_ms: u64,
    /// Currencies seen this stream with no rate in `[goals.rates]`: they counted nothing.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unpriced: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GoalError {
    #[error("no goal `{0}`")]
    NotFound(String),
    #[error("{0}")]
    Invalid(String),
    #[error("{path}: {message}")]
    Io { path: PathBuf, message: String },
}

/// The file's shape.
#[derive(Debug, Default, Serialize, Deserialize)]
struct File {
    goals: Vec<Goal>,
}

/// Every goal, kept in a file (or in memory, for tests).
#[derive(Debug, Default)]
pub struct Goals {
    path: Option<PathBuf>,
    rates: Rates,
    goals: Vec<Goal>,
}

impl Goals {
    /// Goals kept nowhere: they last as long as this value.
    pub fn in_memory(rates: Rates) -> Self {
        Self {
            path: None,
            rates,
            goals: Vec::new(),
        }
    }

    /// Reads the goals in `path` (none if it isn't there yet). A file that can't be read is
    /// moved aside to `<path>.bad`, so the next save doesn't lose it, and goals start empty;
    /// the second value says so.
    pub fn open(path: impl Into<PathBuf>, rates: Rates) -> (Self, Option<String>) {
        let path = path.into();
        let mut g = Self {
            path: Some(path.clone()),
            rates,
            goals: Vec::new(),
        };
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (g, None),
            Err(e) => return (g, Some(format!("{}: {e}", path.display()))),
        };
        match serde_json::from_slice::<File>(&bytes) {
            Ok(f) => {
                g.goals = f
                    .goals
                    .into_iter()
                    .filter(|goal| goal.spec.clone().checked().is_ok() && goal.spec.id.is_some())
                    .take(MAX_GOALS)
                    .collect();
                (g, None)
            }
            Err(e) => {
                let aside = path.with_extension("json.bad");
                let _ = std::fs::rename(&path, &aside);
                (
                    g,
                    Some(format!(
                        "{}: {e}; moved to {} and starting with no goals",
                        path.display(),
                        aside.display()
                    )),
                )
            }
        }
    }

    pub fn rates(&self) -> &Rates {
        &self.rates
    }

    pub fn is_empty(&self) -> bool {
        self.goals.is_empty()
    }

    fn find(&mut self, id: &str) -> Result<&mut Goal, GoalError> {
        self.goals
            .iter_mut()
            .find(|g| g.id() == id)
            .ok_or_else(|| GoalError::NotFound(id.to_owned()))
    }

    /// Makes a goal, or replaces the one with the spec's id. Returns its id.
    pub fn set(&mut self, spec: GoalSpec, store: &Store, now_ms: u64) -> Result<String, GoalError> {
        let mut spec = spec.checked()?;
        let existing = spec
            .id
            .as_deref()
            .and_then(|id| self.goals.iter().position(|g| g.id() == id));
        if let Some(i) = existing {
            let g = &mut self.goals[i];
            let same = g.spec.counts_like(&spec);
            g.spec = spec;
            if !same {
                g.restart(store, now_ms);
            }
        } else {
            if self.goals.len() >= MAX_GOALS {
                return Err(GoalError::Invalid(format!(
                    "there are already {MAX_GOALS} goals: delete one first"
                )));
            }
            if spec.id.is_none() {
                let n = (1..)
                    .find(|n| !self.goals.iter().any(|g| g.id() == format!("goal-{n}")))
                    .expect("fewer than MAX_GOALS goals");
                spec.id = Some(format!("goal-{n}"));
            }
            let mut g = Goal {
                spec,
                carried: 0,
                since: 0,
                started_ms: 0,
            };
            g.restart(store, now_ms);
            self.goals.push(g);
        }
        let id = spec_id(&self.goals, existing);
        self.save()?;
        Ok(id)
    }

    /// Back to zero, counting from now.
    pub fn reset(&mut self, id: &str, store: &Store, now_ms: u64) -> Result<(), GoalError> {
        self.find(id)?.restart(store, now_ms);
        self.save()
    }

    pub fn delete(&mut self, id: &str) -> Result<(), GoalError> {
        self.find(id)?;
        self.goals.retain(|g| g.id() != id);
        self.save()
    }

    /// Call while the session is still open, just before it closes: `until_reset` goals carry
    /// what this stream added, `stream` goals start again. Calling it twice adds nothing.
    pub fn end_of_stream(&mut self, store: &Store, now_ms: u64) -> Result<(), GoalError> {
        if self.goals.is_empty() {
            return Ok(());
        }
        let rates = self.rates.clone();
        for g in &mut self.goals {
            match g.spec.window {
                Window::UntilReset => {
                    let (add, _) = g.session_progress(store, &rates);
                    g.carried = g.carried.saturating_add(add);
                    g.since = store.last_id();
                }
                Window::Stream => g.restart(store, now_ms),
            }
        }
        self.save()
    }

    /// Every goal with its progress.
    pub fn view(&self, store: &Store) -> Vec<GoalView> {
        self.goals
            .iter()
            .map(|g| {
                let (session, unpriced) = g.session_progress(store, &self.rates);
                let progress = match g.spec.window {
                    Window::Stream => session,
                    Window::UntilReset => g.carried.saturating_add(session),
                };
                GoalView {
                    spec: g.spec.clone(),
                    unit: g.spec.preset.unit(),
                    progress,
                    started_ms: g.started_ms,
                    unpriced: unpriced.into_iter().collect(),
                }
            })
            .collect()
    }

    /// What a test event would add to each goal it counts for: never stored, only shown.
    pub fn test_worth(&self, e: &StreamEvent) -> BTreeMap<String, u64> {
        self.goals
            .iter()
            .filter_map(|g| {
                let (n, _) = worth(&g.spec, e, &self.rates);
                (n > 0).then(|| (g.id().to_owned(), n))
            })
            .collect()
    }

    fn save(&self) -> Result<(), GoalError> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let io = |e: std::io::Error| GoalError::Io {
            path: path.clone(),
            message: e.to_string(),
        };
        let json = serde_json::to_vec_pretty(&File {
            goals: self.goals.clone(),
        })
        .expect("goals always serialize");
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(io)?;
        }
        // Whole or not at all: a crash mid-write leaves the old file.
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json).map_err(io)?;
        std::fs::rename(&tmp, path).map_err(io)
    }
}

/// The id of the goal just set: the replaced one, or the last pushed.
fn spec_id(goals: &[Goal], existing: Option<usize>) -> String {
    let g = match existing {
        Some(i) => &goals[i],
        None => goals.last().expect("just pushed"),
    };
    g.id().to_owned()
}

/// The longest platform goal id kept, its `twitch-` prefix included.
pub const MAX_PLATFORM_GOAL_ID: usize = 64;

/// A goal a platform keeps itself (#279): Twitch's, from `channel.goal.*` and
/// `GET /helix/goals`. Shown beside Castwright's own goals, never counted or changed here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformGoal {
    /// `twitch-<Twitch's id>`.
    pub id: String,
    /// Where it lives: `twitch`.
    pub source: Platform,
    /// Twitch's type: `follow`, `subscription`, `subscription_count`, `new_subscription`,
    /// `new_subscription_count`, `new_bit`, `new_cheerer`, …
    #[serde(rename = "type")]
    pub kind: String,
    /// The goal's description on the platform (may be empty).
    pub label: String,
    /// What progress and target are in: `follows`, `points` (sub points), `subs`, `bits`,
    /// `cheerers`, or `count` for a type Castwright doesn't know.
    pub unit: String,
    pub progress: u64,
    pub target: u64,
}

impl PlatformGoal {
    /// The unit a Twitch goal type counts in.
    pub fn twitch_unit(kind: &str) -> &'static str {
        match kind {
            "follow" => "follows",
            "subscription" | "new_subscription" => "points",
            "subscription_count" | "new_subscription_count" => "subs",
            "new_bit" => "bits",
            "new_cheerer" => "cheerers",
            _ => "count",
        }
    }
}

/// What a platform's client says about its goals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlatformGoalUpdate {
    /// Everything the platform has now (on connect): replaces that platform's goals.
    Seed(Platform, Vec<PlatformGoal>),
    /// A goal began or moved.
    Set(PlatformGoal),
    /// A goal ended: it leaves the list.
    End(String),
}

/// The platform a goal id belongs to, if it's a platform goal's (`twitch-…`).
pub fn platform_goal(id: &str) -> Option<Platform> {
    id.starts_with("twitch-").then_some(Platform::Twitch)
}

/// Platform goals, in the order they began.
#[derive(Debug, Clone, Default)]
pub struct PlatformGoals(Vec<PlatformGoal>);

impl PlatformGoals {
    /// Applies an update. Returns whether the list changed.
    pub fn apply(&mut self, u: PlatformGoalUpdate) -> bool {
        let before = self.0.clone();
        match u {
            PlatformGoalUpdate::Seed(source, goals) => {
                self.0.retain(|g| g.source != source);
                for g in goals {
                    self.set(g);
                }
            }
            PlatformGoalUpdate::Set(g) => self.set(g),
            PlatformGoalUpdate::End(id) => self.0.retain(|g| g.id != id),
        }
        self.0 != before
    }

    fn set(&mut self, g: PlatformGoal) {
        if let Some(x) = self.0.iter_mut().find(|x| x.id == g.id) {
            *x = g;
        } else if self.0.len() < MAX_GOALS {
            self.0.push(g);
        }
    }

    pub fn list(&self) -> &[PlatformGoal] {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream_events::{Removal, User};

    fn twitch(id: &str, progress: u64) -> PlatformGoal {
        PlatformGoal {
            id: format!("twitch-{id}"),
            source: Platform::Twitch,
            kind: "follow".into(),
            label: "Follows".into(),
            unit: PlatformGoal::twitch_unit("follow").into(),
            progress,
            target: 100,
        }
    }

    #[test]
    fn platform_goals_seed_move_and_end() {
        let mut p = PlatformGoals::default();
        p.apply(PlatformGoalUpdate::Seed(
            Platform::Twitch,
            vec![twitch("a", 1), twitch("b", 2)],
        ));
        p.apply(PlatformGoalUpdate::Set(twitch("a", 5)));
        p.apply(PlatformGoalUpdate::Set(twitch("c", 0)));
        let ids: Vec<_> = p
            .list()
            .iter()
            .map(|g| (g.id.as_str(), g.progress))
            .collect();
        assert_eq!(ids, [("twitch-a", 5), ("twitch-b", 2), ("twitch-c", 0)]);
        assert!(p.apply(PlatformGoalUpdate::End("twitch-b".into())));
        assert!(
            !p.apply(PlatformGoalUpdate::End("twitch-b".into())),
            "nothing to drop"
        );
        // A new seed is all there is: goals that ended while away are gone.
        p.apply(PlatformGoalUpdate::Seed(
            Platform::Twitch,
            vec![twitch("c", 9)],
        ));
        assert_eq!(p.list(), [twitch("c", 9)]);
        let v = serde_json::to_value(&p.list()[0]).unwrap();
        assert_eq!(v["source"], "twitch");
        assert_eq!(v["type"], "follow");
        assert_eq!(v["unit"], "follows");
    }

    #[test]
    fn castwright_goals_cant_take_a_twitch_id() {
        let mut goals = Goals::in_memory(Rates::default());
        let dir = std::env::temp_dir().join(format!("cw-goals-twitch-id-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();
        let spec: GoalSpec = serde_json::from_value(
            serde_json::json!({"id": "twitch-x", "preset": "followers", "target": 5}),
        )
        .unwrap();
        match goals.set(spec, &store, 0) {
            Err(GoalError::Invalid(m)) => assert!(m.contains("set it on Twitch"), "{m}"),
            other => panic!("{other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    use std::sync::atomic::{AtomicU32, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let d = std::env::temp_dir().join(format!(
                "cw-goals-{}-{}",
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

    fn ev(platform: Platform, kind: Kind, who: &str, amount: Option<Amount>) -> StreamEvent {
        static N: AtomicU32 = AtomicU32::new(0);
        StreamEvent {
            id: 0,
            platform_id: Some(format!("p{}", N.fetch_add(1, Ordering::Relaxed))),
            at: "2026-12-06T20:00:00Z".to_owned(),
            platform,
            kind,
            user: user(who),
            amount,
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

    /// A recipient of a gift: never counted on its own.
    fn gifted(mut e: StreamEvent) -> StreamEvent {
        e.gifted = true;
        e
    }

    fn subs(count: u32, tier: Option<&str>) -> Option<Amount> {
        Some(Amount::Subs {
            count,
            tier: tier.map(String::from),
        })
    }

    fn money(dollars: u64, currency: &str) -> Option<Amount> {
        Some(Amount::Money {
            micros: dollars * 1_000_000,
            currency: currency.into(),
        })
    }

    fn spec(preset: Preset, target: u64) -> GoalSpec {
        GoalSpec {
            id: None,
            preset,
            target,
            window: Window::Stream,
            label: None,
            weights: vec![],
            tier_points: false,
        }
    }

    fn progress(goals: &Goals, store: &Store, id: &str) -> u64 {
        goals
            .view(store)
            .into_iter()
            .find(|g| g.spec.id.as_deref() == Some(id))
            .unwrap()
            .progress
    }

    /// Both platforms, every kind the presets care about, and some they don't.
    fn mixed_stream(store: &mut Store) {
        use Kind::*;
        use Platform::*;
        for e in [
            ev(Twitch, Sub, "a", subs(1, Some("Tier 1"))),
            ev(Twitch, Sub, "b", subs(1, Some("Tier 3"))),
            ev(Twitch, Resub, "c", subs(1, Some("Tier 2"))),
            ev(Twitch, Gift, "d", subs(5, Some("Tier 2"))),
            gifted(ev(Twitch, Sub, "d1", subs(1, Some("Tier 2")))),
            gifted(ev(Youtube, Member, "f1", subs(1, None))),
            ev(Youtube, Member, "e", subs(1, Some("Gold"))),
            ev(Youtube, MemberGift, "f", subs(3, None)),
            ev(Youtube, MemberMilestone, "g", subs(1, None)),
            ev(Twitch, Cheer, "h", Some(Amount::Bits { bits: 250 })),
            ev(Youtube, SuperChat, "i", money(5, "USD")),
            ev(Youtube, SuperSticker, "j", money(10, "EUR")),
            ev(Youtube, SuperChat, "k", money(1000, "JPY")),
            ev(External, Donation, "l", money(3, "usd")),
            ev(Twitch, Charity, "m", money(50, "USD")),
            ev(Twitch, Follow, "n", None),
            ev(Twitch, Follow, "o", None),
            ev(Twitch, Raid, "p", Some(Amount::Viewers { viewers: 40 })),
        ] {
            store.record(e).unwrap();
        }
    }

    #[test]
    fn presets_weigh_both_platforms() {
        let dir = TempDir::new();
        let mut store = Store::open(&dir.0).unwrap();
        let mut goals = Goals::in_memory(Rates::new([("EUR".into(), 1.10)]));
        let ids: Vec<String> = [
            Preset::Subs,
            Preset::Support,
            Preset::Followers,
            Preset::Gifts,
        ]
        .into_iter()
        .map(|p| goals.set(spec(p, 100), &store, 1).unwrap())
        .collect();
        store.open_session(1_000).unwrap();
        mixed_stream(&mut store);

        // Subs: T1 1 + T3 6 + 5 gifted T2 at 2 = 17 on Twitch; 1 member + 3 gifted on YouTube.
        assert_eq!(progress(&goals, &store, &ids[0]), 17 + 4);
        // Support: 250 bits + $5 + €10 at 1.10 + $3; the yen has no rate, charity isn't support.
        assert_eq!(progress(&goals, &store, &ids[1]), 250 + 500 + 1100 + 300);
        assert_eq!(progress(&goals, &store, &ids[2]), 2);
        assert_eq!(progress(&goals, &store, &ids[3]), 5 + 3);

        let support = &goals.view(&store)[1];
        assert_eq!(support.unit, "usd_cents");
        assert_eq!(support.unpriced, vec!["JPY".to_string()]);
    }

    #[test]
    fn a_custom_goal_weighs_what_it_is_told() {
        let dir = TempDir::new();
        let mut store = Store::open(&dir.0).unwrap();
        let mut goals = Goals::in_memory(Rates::default());
        let mut s = spec(Preset::Custom, 1000);
        s.weights = vec![
            Weight {
                kind: Kind::Sub,
                weight: 10,
            },
            Weight {
                kind: Kind::Member,
                weight: 10,
            },
            Weight {
                kind: Kind::Follow,
                weight: 1,
            },
            Weight {
                kind: Kind::Raid,
                weight: 5,
            },
            Weight {
                kind: Kind::Charity,
                weight: 1,
            },
        ];
        s.tier_points = true;
        let id = goals.set(s, &store, 1).unwrap();
        store.open_session(1_000).unwrap();
        mixed_stream(&mut store);
        // Subs (1 + 6) * 10, a member * 10, two follows, a raid * 5, $50 to charity in cents.
        assert_eq!(progress(&goals, &store, &id), 70 + 10 + 2 + 5 + 5000);
    }

    #[test]
    fn tests_and_removals() {
        let dir = TempDir::new();
        let mut store = Store::open(&dir.0).unwrap();
        let mut goals = Goals::in_memory(Rates::default());
        let id = goals.set(spec(Preset::Gifts, 50), &store, 1).unwrap();
        store.open_session(1_000).unwrap();
        let mut test = ev(Platform::Twitch, Kind::Gift, "t", subs(10, None));
        test.test = true;
        assert_eq!(goals.test_worth(&test).get(&id), Some(&10));
        store.record(test).unwrap();
        assert_eq!(progress(&goals, &store, &id), 0, "test events never count");

        store
            .record(ev(Platform::Twitch, Kind::Gift, "troll", subs(5, None)))
            .unwrap();
        let removed = store
            .remove(&Removal {
                platform: Platform::Twitch,
                user: user("troll"),
                message_id: None,
                event_id: None,
            })
            .unwrap();
        assert_eq!(removed.hidden.len(), 1);
        assert_eq!(
            progress(&goals, &store, &id),
            5,
            "a removal doesn't take progress back"
        );
    }

    #[test]
    fn windows_carry_or_restart_and_reset_zeroes() {
        let dir = TempDir::new();
        let mut store = Store::open(dir.0.join("events")).unwrap();
        let path = dir.0.join("goals.json");
        let (mut goals, warning) = Goals::open(&path, Rates::default());
        assert_eq!(warning, None);
        let stream = goals.set(spec(Preset::Followers, 10), &store, 1).unwrap();
        let mut s = spec(Preset::Followers, 10);
        s.window = Window::UntilReset;
        s.id = Some("season".into());
        let season = goals.set(s, &store, 1).unwrap();
        assert_eq!(season, "season");

        let follow = |store: &mut Store, n: usize| {
            for _ in 0..n {
                store
                    .record(ev(Platform::Twitch, Kind::Follow, "x", None))
                    .unwrap();
            }
        };
        store.open_session(1_000).unwrap();
        follow(&mut store, 3);
        goals.end_of_stream(&store, 2_000).unwrap();
        goals.end_of_stream(&store, 2_000).unwrap(); // twice adds nothing
        store.close_session(2_000).unwrap();

        // A restart between streams keeps what was carried.
        drop(goals);
        let (mut goals, _) = Goals::open(&path, Rates::default());
        let mut store = Store::open(dir.0.join("events")).unwrap();
        store.open_session(3_000).unwrap();
        follow(&mut store, 2);
        assert_eq!(progress(&goals, &store, &stream), 2);
        assert_eq!(progress(&goals, &store, &season), 5);

        goals.reset(&season, &store, 4_000).unwrap();
        assert_eq!(progress(&goals, &store, &season), 0);
        assert_eq!(goals.view(&store)[1].started_ms, 4_000);
        follow(&mut store, 1);
        assert_eq!(progress(&goals, &store, &season), 1);
        assert_eq!(progress(&goals, &store, &stream), 3);

        // A new target keeps progress; a new preset starts over.
        let mut s = spec(Preset::Followers, 99);
        s.id = Some(stream.clone());
        goals.set(s.clone(), &store, 5_000).unwrap();
        assert_eq!(progress(&goals, &store, &stream), 3);
        s.preset = Preset::Gifts;
        goals.set(s, &store, 5_000).unwrap();
        assert_eq!(progress(&goals, &store, &stream), 0);

        goals.delete(&stream).unwrap();
        assert_eq!(goals.view(&store).len(), 1);
        assert_eq!(
            goals.delete(&stream),
            Err(GoalError::NotFound(stream.clone()))
        );
    }

    #[test]
    fn specs_are_checked() {
        let dir = TempDir::new();
        let store = Store::open(&dir.0).unwrap();
        let mut goals = Goals::in_memory(Rates::default());
        let err = |s: GoalSpec, goals: &mut Goals| match goals.set(s, &store, 1) {
            Err(GoalError::Invalid(m)) => m,
            other => panic!("{other:?}"),
        };
        assert!(err(spec(Preset::Subs, 0), &mut goals).contains("target"));
        let mut s = spec(Preset::Subs, 5);
        s.id = Some("Bad Id".into());
        assert!(err(s, &mut goals).contains("goal id"));
        let mut s = spec(Preset::Subs, 5);
        s.label = Some("x".repeat(61));
        assert!(err(s, &mut goals).contains("label"));
        assert!(err(spec(Preset::Custom, 5), &mut goals).contains("weights"));
        let mut s = spec(Preset::Custom, 5);
        s.weights = vec![Weight {
            kind: Kind::HypeTrain,
            weight: 1,
        }];
        assert!(err(s, &mut goals).contains("hype"));
        let mut s = spec(Preset::Subs, 5);
        s.tier_points = true;
        assert!(err(s, &mut goals).contains("custom"));

        let mut s = spec(Preset::Subs, 5);
        s.label = Some("  ".into());
        let id = goals.set(s, &store, 1).unwrap();
        assert_eq!(id, "goal-1");
        assert_eq!(goals.view(&store)[0].spec.label, None);
    }

    #[test]
    fn rates_come_from_the_config() {
        let extra: toml::Table = toml::from_str(
            "[goals.rates]\nEUR = 1.08\ngbp = 1.27\nJPY = 0.0067\nCAD = 0\nXX = 1.0\n",
        )
        .unwrap();
        let (rates, problems) = Rates::from_config(&extra);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert_eq!(rates.usd_cents(10_000_000, "eur"), Some(1080));
        assert_eq!(rates.usd_cents(1_000_000, "GBP"), Some(127));
        assert_eq!(rates.usd_cents(1_000_000_000, "JPY"), Some(670));
        assert_eq!(rates.usd_cents(2_500_000, "USD"), Some(250));
        assert_eq!(rates.usd_cents(1_000_000, "CAD"), None);
    }

    #[test]
    fn a_bad_file_is_moved_aside() {
        let dir = TempDir::new();
        std::fs::create_dir_all(&dir.0).unwrap();
        let path = dir.0.join("goals.json");
        std::fs::write(&path, b"{not json").unwrap();
        let (goals, warning) = Goals::open(&path, Rates::default());
        assert!(goals.is_empty());
        assert!(warning.unwrap().contains("moved"));
        assert!(dir.0.join("goals.json.bad").exists());
    }
}
