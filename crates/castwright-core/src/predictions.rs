// SPDX-License-Identifier: AGPL-3.0-or-later
//! "Will it live?" (#686): a prediction on the job on the bench, on Twitch and YouTube at once,
//! paid in viewer points ([`crate::points`]). Not Twitch's own predictions: those spend Twitch
//! channel points and don't exist on YouTube.
//!
//! No network code here. The API feeds it chat lines and job changes and sends the replies it
//! returns; opening, closing, resolving and cancelling are admin calls.
//!
//! The rules:
//! - **One at a time.** Open → (closed) → resolved or cancelled. Bets go in only while open.
//! - **A bet is `!bet yes <points>` or `!bet no <points>`** (`all` for the whole balance, up to
//!   the most a bet may be). One side per viewer; betting again on the same side adds to it.
//!   The broadcaster doesn't bet.
//! - **The ledger is the truth.** Each bet is a `bet` entry keyed `bet:<prediction>:<n>`, its
//!   side in the note. Settling is one ledger line keyed `prediction:<id>:settle`, so a
//!   prediction pays once, even across a crash or a restart. The state file
//!   (`predictions.json`, beside the ledger) keeps only what isn't in the ledger: the
//!   question, the job, open or closed. Bets are rebuilt from the ledger on start.
//! - **Paying out is parimutuel.** The winners share the whole pot in proportion to their
//!   stakes: everyone gets their stake back plus their share of the losing side. Shares are
//!   whole points; what rounding leaves goes one point at a time to the biggest remainders
//!   (then the biggest stakes, then whoever bet first), so the pot is paid out exactly.
//! - **Nobody called it, nobody loses.** When no one bet on the winning side, every stake is
//!   refunded. Cancelling refunds every stake too.
//! - **The job settles it.** While a prediction is open or closed, the job it was opened on
//!   going to `fixed` resolves it `yes` (it lived), and `dead` resolves it `no`. A prediction
//!   opened with no job on the bench is only resolved by hand.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::bench::{Job, JobStatus};
use crate::chat::{ChatMessage, Kind, Platform};
use crate::points::{self, Points, PointsError, Reason, Wallet, grouped};

/// The longest question.
pub const MAX_QUESTION: usize = 60;
/// How many settled predictions are kept for `recent`.
const RECENT: usize = 5;

/// `[bench.prediction]` in the config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PredictionConfig {
    /// The question when the call doesn't give one.
    pub question: String,
    /// The least one bet may be.
    pub min_bet: u64,
    /// The most one viewer may stake on one prediction.
    pub max_bet: u64,
    /// Resolve from the job's status (fixed → yes, dead → no).
    pub auto_resolve: bool,
    /// Say it in chat, on both platforms, when one opens, closes, resolves or is cancelled.
    pub announce: bool,
}

impl Default for PredictionConfig {
    fn default() -> Self {
        Self {
            question: "Will it live?".into(),
            min_bet: 10,
            max_bet: 10_000,
            auto_resolve: true,
            announce: true,
        }
    }
}

impl PredictionConfig {
    pub(crate) fn check(&self) -> std::result::Result<(), String> {
        let q = self.question.trim();
        if q.is_empty() || q.chars().count() > MAX_QUESTION {
            return Err(format!(
                "`prediction.question` must be 1 to {MAX_QUESTION} characters"
            ));
        }
        if self.min_bet == 0 || self.min_bet > self.max_bet || self.max_bet > points::MAX_AMOUNT {
            return Err(
                "`prediction.min_bet` must be at least 1 and at most `prediction.max_bet`".into(),
            );
        }
        Ok(())
    }
}

/// A side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    /// It lives.
    Yes,
    /// It's dead.
    No,
}

impl Side {
    pub fn as_str(self) -> &'static str {
        match self {
            Side::Yes => "yes",
            Side::No => "no",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "yes" | "y" | "lives" | "live" => Some(Side::Yes),
            "no" | "n" | "dies" | "dead" => Some(Side::No),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// Taking bets.
    Open,
    /// No more bets; waiting on the result.
    Closed,
    /// Paid out.
    Resolved,
    /// Refunded.
    Cancelled,
}

impl State {
    fn settled(self) -> bool {
        matches!(self, State::Resolved | State::Cancelled)
    }
}

/// One viewer's stake.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Bet {
    pub wallet: Wallet,
    pub side: Side,
    pub amount: u64,
    /// Their name when they bet, for the overlay and chat.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// When they first bet, for ties when sharing out.
    #[serde(skip)]
    first_ms: u64,
}

/// What one wallet got back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Paid {
    pub wallet: Wallet,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub amount: u64,
}

/// One prediction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prediction {
    /// When it opened, in ms since the Unix epoch; unique.
    pub id: u64,
    pub question: String,
    /// The job it's about (`job.id`), if one was on the bench.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    /// The device, for the overlay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    pub state: State,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled_ms: Option<u64>,
    /// How it resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<Side>,
    /// Who resolved it: `job` (from the job's status), or the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled_by: Option<String>,
    /// Rebuilt from the ledger, never saved.
    #[serde(skip)]
    pub bets: Vec<Bet>,
    /// What each wallet got back, most first; kept for `recent`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paid: Vec<Paid>,
}

impl Prediction {
    pub fn total(&self, side: Side) -> u64 {
        self.bets
            .iter()
            .filter(|b| b.side == side)
            .map(|b| b.amount)
            .sum()
    }

    pub fn bettors(&self, side: Side) -> usize {
        self.bets.iter().filter(|b| b.side == side).count()
    }

    pub fn pot(&self) -> u64 {
        self.bets.iter().map(|b| b.amount).sum()
    }

    /// As the API and the overlay see it: totals, not every bet.
    pub fn json(&self) -> serde_json::Value {
        let mut v = serde_json::to_value(self).unwrap_or_default();
        v["totals"] =
            serde_json::json!({ "yes": self.total(Side::Yes), "no": self.total(Side::No) });
        v["bettors"] =
            serde_json::json!({ "yes": self.bettors(Side::Yes), "no": self.bettors(Side::No) });
        v["pot"] = self.pot().into();
        if let Some(paid) = v.get_mut("paid").and_then(|p| p.as_array_mut()) {
            paid.truncate(10);
        }
        v
    }

    fn bet_prefix(&self) -> String {
        format!("bet:{}:", self.id)
    }

    fn settle_key(&self) -> String {
        format!("prediction:{}:settle", self.id)
    }
}

/// The parimutuel split: what each bet gets back when `outcome` wins. Everyone on the winning
/// side gets their stake plus a share of the losing side's in proportion to their stake; the
/// points rounding leaves go one each to the biggest remainders. When nobody bet on `outcome`,
/// everyone gets their stake back. The amounts always add up to the pot.
pub fn payouts(bets: &[Bet], outcome: Side) -> Vec<(Wallet, u64)> {
    let win: u64 = bets
        .iter()
        .filter(|b| b.side == outcome)
        .map(|b| b.amount)
        .sum();
    if win == 0 {
        return refunds(bets);
    }
    let lose: u64 = bets
        .iter()
        .filter(|b| b.side != outcome)
        .map(|b| b.amount)
        .sum();
    // (index, amount, remainder), in u128 so a big pot can't overflow.
    let mut shares: Vec<(usize, u64, u128)> = bets
        .iter()
        .enumerate()
        .filter(|(_, b)| b.side == outcome)
        .map(|(i, b)| {
            let num = b.amount as u128 * lose as u128;
            (i, b.amount + (num / win as u128) as u64, num % win as u128)
        })
        .collect();
    let paid: u64 = shares.iter().map(|s| s.1).sum();
    let mut left = win + lose - paid;
    let mut order: Vec<usize> = (0..shares.len()).collect();
    order.sort_by(|&a, &b| {
        let (ba, bb) = (&bets[shares[a].0], &bets[shares[b].0]);
        shares[b]
            .2
            .cmp(&shares[a].2)
            .then(bb.amount.cmp(&ba.amount))
            .then(ba.first_ms.cmp(&bb.first_ms))
            .then(shares[a].0.cmp(&shares[b].0))
    });
    for i in order {
        if left == 0 {
            break;
        }
        shares[i].1 += 1;
        left -= 1;
    }
    shares
        .into_iter()
        .map(|(i, amount, _)| (bets[i].wallet.clone(), amount))
        .collect()
}

/// Every stake back.
pub fn refunds(bets: &[Bet]) -> Vec<(Wallet, u64)> {
    bets.iter().map(|b| (b.wallet.clone(), b.amount)).collect()
}

#[derive(Debug, thiserror::Error)]
pub enum PredictionError {
    /// 409: there's one going, or none, or it's in the wrong state for that.
    #[error("{0}")]
    Conflict(String),
    /// 400.
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Points(#[from] PointsError),
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

type Result<T> = std::result::Result<T, PredictionError>;

fn conflict(m: impl Into<String>) -> PredictionError {
    PredictionError::Conflict(m.into())
}

/// A chat reply, or an announcement for both platforms.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Say {
    /// `None`: both platforms.
    pub platform: Option<Platform>,
    pub text: String,
}

impl Say {
    fn both(text: String) -> Self {
        Self {
            platform: None,
            text,
        }
    }
}

/// What a change did: the prediction after it, and what to say.
#[derive(Debug, Clone, PartialEq)]
pub struct Changed {
    pub prediction: Prediction,
    pub say: Vec<Say>,
}

/// What's kept on disk.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    current: Option<Prediction>,
    #[serde(default)]
    recent: Vec<Prediction>,
}

/// The predictions: the one going, and the last few.
pub struct Predictions {
    path: Option<PathBuf>,
    config: PredictionConfig,
    current: Option<Prediction>,
    recent: Vec<Prediction>,
}

impl Predictions {
    /// Reads the state file at `path` (none: memory only) and rebuilds the current
    /// prediction's bets from `points`' ledger. A prediction the ledger says was settled
    /// while the file wasn't saved is settled here too. A file that can't be read is a warning
    /// and starts empty.
    pub fn load(
        path: Option<PathBuf>,
        config: PredictionConfig,
        points: &Points,
    ) -> (Self, Option<String>) {
        let (saved, warning) = match path.as_deref().map(std::fs::read) {
            None => (Saved::default(), None),
            Some(Ok(bytes)) => match serde_json::from_slice::<Saved>(&bytes) {
                Ok(s) => (s, None),
                Err(e) => (
                    Saved::default(),
                    Some(format!(
                        "{}: {e}; starting with no prediction",
                        path_of(&path)
                    )),
                ),
            },
            Some(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => (Saved::default(), None),
            Some(Err(e)) => (
                Saved::default(),
                Some(format!(
                    "{}: {e}; starting with no prediction",
                    path_of(&path)
                )),
            ),
        };
        let mut p = Self {
            path,
            config,
            current: saved.current,
            recent: saved.recent,
        };
        p.rebuild(points);
        (p, warning)
    }

    pub fn config(&self) -> &PredictionConfig {
        &self.config
    }

    pub fn current(&self) -> Option<&Prediction> {
        self.current.as_ref()
    }

    pub fn recent(&self) -> &[Prediction] {
        &self.recent
    }

    /// The current prediction's bets from the ledger, and its settlement if the ledger has one.
    fn rebuild(&mut self, points: &Points) {
        let Some(p) = self.current.as_mut() else {
            return;
        };
        p.bets.clear();
        for e in points.keyed(&p.bet_prefix()) {
            if e.reason != Reason::Bet {
                continue;
            }
            let Some(side) = e.note.as_deref().and_then(Side::parse) else {
                continue;
            };
            let amount = e.delta.unsigned_abs();
            match p.bets.iter_mut().find(|b| b.wallet == e.wallet) {
                Some(b) => b.amount += amount,
                None => p.bets.push(Bet {
                    wallet: e.wallet.clone(),
                    side,
                    amount,
                    name: points.name(&e.wallet).map(|n| n.display.clone()),
                    first_ms: e.at_ms,
                }),
            }
        }
        if p.state.settled() {
            return;
        }
        // Settled in the ledger, but the file never heard: take the ledger's word.
        if let Some(e) = points.keyed(&p.settle_key()).first() {
            let (state, outcome) = match e.note.as_deref() {
                Some("yes") => (State::Resolved, Some(Side::Yes)),
                Some("no") => (State::Resolved, Some(Side::No)),
                _ => (State::Cancelled, None),
            };
            p.state = state;
            p.outcome = outcome;
            p.settled_ms = Some(e.at_ms);
            let _ = self.finish();
        }
    }

    fn save(&self) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let io = |source| PredictionError::Io {
            path: path.clone(),
            source,
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(io)?;
        }
        let saved = Saved {
            current: self.current.clone(),
            recent: self.recent.clone(),
        };
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&saved).unwrap_or_default()).map_err(io)?;
        std::fs::rename(&tmp, path).map_err(io)
    }

    /// Moves a settled current prediction into `recent`, and saves.
    fn finish(&mut self) -> Result<()> {
        if let Some(p) = self.current.take_if(|p| p.state.settled()) {
            self.recent.insert(0, p);
            self.recent.truncate(RECENT);
        }
        self.save()
    }

    fn going(&mut self) -> Result<&mut Prediction> {
        self.current
            .as_mut()
            .ok_or_else(|| conflict("there's no prediction going"))
    }

    /// Opens a prediction on `job` (the one on the bench, if any).
    pub fn open(
        &mut self,
        points: &Points,
        question: Option<String>,
        job: Option<&Job>,
        now_ms: u64,
    ) -> Result<Changed> {
        if !points.enabled() {
            return Err(conflict(
                "viewer points are off: predictions are paid in them",
            ));
        }
        if self.current.is_some() {
            return Err(conflict(
                "a prediction is going already: resolve or cancel it first",
            ));
        }
        let question = question
            .map(|q| q.trim().to_string())
            .unwrap_or_else(|| self.config.question.clone());
        if question.is_empty() || question.chars().count() > MAX_QUESTION {
            return Err(PredictionError::Invalid(format!(
                "`question` must be 1 to {MAX_QUESTION} characters"
            )));
        }
        // Ids only grow, even if the clock steps back.
        let last = self.recent.first().map_or(0, |p| p.id);
        let p = Prediction {
            id: now_ms.max(last + 1),
            question,
            job_id: job.and_then(|j| j.id.clone()),
            device: job.map(|j| j.device.clone()),
            state: State::Open,
            closed_ms: None,
            settled_ms: None,
            outcome: None,
            settled_by: None,
            bets: Vec::new(),
            paid: Vec::new(),
        };
        self.current = Some(p.clone());
        self.save()?;
        let unit = &points.config().name;
        let about = p
            .device
            .as_deref()
            .map(|d| format!(" {d}"))
            .unwrap_or_default();
        let say = self.config.announce.then(|| {
            Say::both(format!(
                "{}{about} — !bet yes <{unit}> or !bet no <{unit}>",
                p.question
            ))
        });
        Ok(Changed {
            prediction: p,
            say: say.into_iter().collect(),
        })
    }

    /// Stops taking bets.
    pub fn close(&mut self, now_ms: u64) -> Result<Changed> {
        let announce = self.config.announce;
        let p = self.going()?;
        if p.state != State::Open {
            return Err(conflict("bets are closed already"));
        }
        p.state = State::Closed;
        p.closed_ms = Some(now_ms);
        let p = p.clone();
        self.save()?;
        let say = announce.then(|| {
            Say::both(format!(
                "Bets are closed: yes {} · no {}.",
                grouped(p.total(Side::Yes)),
                grouped(p.total(Side::No))
            ))
        });
        Ok(Changed {
            prediction: p,
            say: say.into_iter().collect(),
        })
    }

    /// Pays out the current prediction as `outcome`, or refunds it (`None`: cancelled).
    fn settle(
        &mut self,
        points: &mut Points,
        outcome: Option<Side>,
        by: &str,
        now_ms: u64,
    ) -> Result<Changed> {
        let announce = self.config.announce;
        let unit = points.config().name.clone();
        let p = self.going()?;
        let (credits, reason, note) = match outcome {
            Some(o) => {
                let win = p.total(o) > 0;
                (
                    payouts(&p.bets, o),
                    if win { Reason::Payout } else { Reason::Refund },
                    o.as_str(),
                )
            }
            None => (refunds(&p.bets), Reason::Refund, "cancel"),
        };
        points.settle(&credits, reason, by, &p.settle_key(), note, now_ms)?;
        let names: HashMap<&Wallet, Option<String>> =
            p.bets.iter().map(|b| (&b.wallet, b.name.clone())).collect();
        let mut paid: Vec<Paid> = credits
            .iter()
            .filter(|(_, a)| *a > 0)
            .map(|(w, a)| Paid {
                wallet: w.clone(),
                name: names.get(w).cloned().flatten(),
                amount: *a,
            })
            .collect();
        paid.sort_by_key(|p| std::cmp::Reverse(p.amount));
        p.state = if outcome.is_some() {
            State::Resolved
        } else {
            State::Cancelled
        };
        p.outcome = outcome;
        p.settled_ms = Some(now_ms);
        p.settled_by = Some(by.to_owned());
        p.closed_ms.get_or_insert(now_ms);
        p.paid = paid;
        let p = p.clone();
        self.finish()?;
        let text = match outcome {
            None => "Prediction cancelled: every stake went back.".to_string(),
            Some(o) if p.total(o) == 0 => {
                format!("{} Nobody called it, so every stake went back.", verdict(o))
            }
            Some(o) => format!(
                "{} {} {} split {} {unit}.",
                verdict(o),
                p.bettors(o),
                if p.bettors(o) == 1 {
                    "viewer"
                } else {
                    "viewers"
                },
                grouped(p.pot())
            ),
        };
        Ok(Changed {
            prediction: p,
            say: announce.then(|| Say::both(text)).into_iter().collect(),
        })
    }

    /// Resolves the current prediction by hand.
    pub fn resolve(
        &mut self,
        points: &mut Points,
        outcome: Side,
        by: &str,
        now_ms: u64,
    ) -> Result<Changed> {
        self.settle(points, Some(outcome), by, now_ms)
    }

    /// Cancels the current prediction and refunds every stake.
    pub fn cancel(&mut self, points: &mut Points, by: &str, now_ms: u64) -> Result<Changed> {
        self.settle(points, None, by, now_ms)
    }

    /// The job on the bench changed: resolves the prediction on it when it's `fixed` (yes) or
    /// `dead` (no). Nothing for another job, another status, or with `auto_resolve` off.
    pub fn on_job(
        &mut self,
        points: &mut Points,
        job: Option<&Job>,
        now_ms: u64,
    ) -> Result<Option<Changed>> {
        if !self.config.auto_resolve {
            return Ok(None);
        }
        let (Some(p), Some(job)) = (&self.current, job) else {
            return Ok(None);
        };
        if p.job_id.is_none() || p.job_id != job.id {
            return Ok(None);
        }
        let outcome = match job.status {
            Some(JobStatus::Fixed) => Side::Yes,
            Some(JobStatus::Dead) => Side::No,
            _ => return Ok(None),
        };
        self.settle(points, Some(outcome), "job", now_ms).map(Some)
    }

    /// A chat line: `!bet` while a prediction is going. Returns what to say, if anything, and
    /// whether the prediction changed (a bet went in).
    pub fn on_chat(
        &mut self,
        points: &mut Points,
        m: &ChatMessage,
        now_ms: u64,
    ) -> Result<(Option<Say>, bool)> {
        if m.kind == Kind::System || !points.enabled() {
            return Ok((None, false));
        }
        let text = crate::bench::message_text(m);
        let mut words = text.split_whitespace();
        if !words.next().is_some_and(|w| w.eq_ignore_ascii_case("!bet")) {
            return Ok((None, false));
        }
        let who = format!("@{}", m.user.display.trim_start_matches('@'));
        let reply = |text: String| {
            Some(Say {
                platform: Some(m.platform),
                text,
            })
        };
        let unit = points.config().name.clone();
        let (min, max) = (self.config.min_bet, self.config.max_bet);
        let Some(p) = self.current.as_mut() else {
            return Ok((reply(format!("{who} there's no prediction going.")), false));
        };
        let side = words.next().and_then(Side::parse);
        let amount = words.next();
        // A linked viewer bets from the one wallet, on either platform.
        let wallet = points.home(&Wallet::new(m.platform, &m.user.id));
        let Some(side) = side else {
            // `!bet` alone: where it stands.
            return Ok((
                reply(format!(
                    "{who} {} yes {} ({}) · no {} ({}){}",
                    p.question,
                    grouped(p.total(Side::Yes)),
                    p.bettors(Side::Yes),
                    grouped(p.total(Side::No)),
                    p.bettors(Side::No),
                    if p.state == State::Open {
                        format!(" — !bet yes|no <{unit}>")
                    } else {
                        " — bets are closed".into()
                    }
                )),
                false,
            ));
        };
        if p.state != State::Open {
            return Ok((reply(format!("{who} bets are closed.")), false));
        }
        if m.user.roles.iter().any(|r| r == "broadcaster") {
            return Ok((None, false));
        }
        let mine = p.bets.iter().find(|b| b.wallet == wallet);
        if let Some(b) = mine
            && b.side != side
        {
            return Ok((
                reply(format!(
                    "{who} you're on {} already: one side per viewer.",
                    b.side.as_str()
                )),
                false,
            ));
        }
        let staked = mine.map_or(0, |b| b.amount);
        let room = max.saturating_sub(staked);
        let balance = points.balance(&wallet);
        let amount = match amount.map(|a| a.to_lowercase()) {
            Some(a) if a == "all" => balance.min(room),
            Some(a) => match a.replace(',', "").parse::<u64>() {
                Ok(n) => n,
                Err(_) => {
                    return Ok((reply(format!("{who} !bet yes|no <{unit}>")), false));
                }
            },
            None => return Ok((reply(format!("{who} !bet yes|no <{unit}>")), false)),
        };
        if room == 0 {
            return Ok((
                reply(format!(
                    "{who} that's the most one viewer may stake ({}).",
                    grouped(max)
                )),
                false,
            ));
        }
        if amount < min || amount > room {
            return Ok((
                reply(format!(
                    "{who} a bet is {} to {} {unit}.",
                    grouped(min),
                    grouped(room)
                )),
                false,
            ));
        }
        let n = points.keyed(&p.bet_prefix()).len();
        let key = format!("{}{n}", p.bet_prefix());
        let by = format!("chat:{}:{}", m.platform.as_str(), m.user.id);
        match points.bet(&wallet, amount, &by, key, side.as_str(), now_ms) {
            Ok(_) => {}
            Err(PointsError::Insufficient { balance }) => {
                return Ok((
                    reply(format!("{who} you only have {} {unit}.", grouped(balance))),
                    false,
                ));
            }
            Err(e) => return Err(e.into()),
        }
        match p.bets.iter_mut().find(|b| b.wallet == wallet) {
            Some(b) => b.amount += amount,
            None => p.bets.push(Bet {
                wallet,
                side,
                amount,
                name: Some(m.user.display.clone()),
                first_ms: now_ms,
            }),
        }
        let total = staked + amount;
        Ok((
            reply(format!(
                "{who} {} {unit} on {}. Pot: {}.",
                grouped(total),
                side.as_str(),
                grouped(p.pot())
            )),
            true,
        ))
    }
}

fn verdict(o: Side) -> &'static str {
    match o {
        Side::Yes => "It lived!",
        Side::No => "It's dead.",
    }
}

fn path_of(p: &Option<PathBuf>) -> String {
    p.as_deref()
        .map(Path::display)
        .map(|d| d.to_string())
        .unwrap_or_default()
}

/// The state file's place, beside the points ledger.
pub fn state_path(state_dir: &Path) -> PathBuf {
    state_dir.join("points").join("predictions.json")
}

#[cfg(test)]
mod tests;
