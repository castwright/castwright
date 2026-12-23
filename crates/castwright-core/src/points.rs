// SPDX-License-Identifier: AGPL-3.0-or-later
//! Viewer points (#684): one currency for Twitch and YouTube viewers, earned by watching and
//! chatting, by following, subbing, cheering, Super Chats and raids, and spent through plugins.
//!
//! No network code here. The API feeds it chat messages and stream events, calls
//! [`Points::tick`] while live, and sends the chat replies it returns through the chat plugin.
//!
//! **A wallet is one viewer on one platform**: `(platform, user id)`, the platform's own id
//! (a Twitch user id, a YouTube channel id), never a name. A viewer can **link** their Twitch
//! and YouTube accounts into one wallet: the YouTube side's balance moves to the Twitch side in
//! one `link` change, and from then on everything aimed at either account (earning, `!give`,
//! spends, balance lookups) lands on the Twitch one. The link itself lives in the ledger too,
//! so it replays, exports and rolls back like any other change. See [`Points::link`].
//!
//! **Every change is a ledger entry**, kept in an append-only JSON-lines file and replayed on
//! open, so a balance is always the sum of its entries. An entry says how much, why, who did it
//! and the balance after. Rules the rest relies on:
//! - **One change, one line.** A give moves points out of one wallet and into another in one
//!   line, so a crash can't land half of it. A minute of watch points is one line for every
//!   wallet it pays.
//! - **Disk first.** The line is written (and synced) before memory changes, so a failed write
//!   changes nothing.
//! - **Nothing pays twice.** A stream event pays under `event:<platform>:<platform id>` and a
//!   plugin's spend or award with a `ref` is kept under `spend:<plugin>:<ref>` or
//!   `award:<plugin>:<ref>`; a key already in the
//!   ledger is a duplicate. Relay redeliveries, a YouTube reconnect re-sending a page and a
//!   plugin retrying after a timeout all land here.
//! - **A rollback is an entry too**, never an edit: it reverses the entry it names (both sides
//!   of a give), at most once. A balance never goes below zero, so a rollback takes back what's
//!   still there and the entry says how much that was.
//! - **Who chatted survives a restart within a stream.** Watch points go to wallets that
//!   chatted in the last `chat_window_minutes`. The engine keeps that in memory and the API
//!   keeps per-stream chatter counts on disk ([`crate::chatters`]); after a restart mid-stream
//!   it hands them back through [`Points::restore_chatters`]. The window still counts from
//!   each viewer's last message, so the time the engine was down eats into it, and the first
//!   minute after a restart is due a minute after the first tick: downtime never pays.
//! - **Points are off by default**: nothing earns, no command answers and no ledger is written
//!   until `[points] enabled = true`. The spend API and the routes still read what's there.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::chat::{ChatMessage, Part, Platform};
use crate::goals::Rates;
use crate::stream_events::{self, Amount, Kind, StreamEvent};

/// The most points one change may move, and the most a balance may hold.
pub const MAX_AMOUNT: u64 = 1_000_000_000_000;
/// The longest `note` a spend may carry.
pub const MAX_NOTE: usize = 200;
/// The longest `ref` a spend may carry.
pub const MAX_REF: usize = 100;

/// One viewer's wallet: a platform and that platform's user id.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Wallet {
    pub platform: Platform,
    pub user_id: String,
}

impl Wallet {
    pub fn new(platform: Platform, user_id: impl Into<String>) -> Self {
        Self {
            platform,
            user_id: user_id.into(),
        }
    }
}

/// Why a balance changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// A minute live while chatting.
    Watch,
    Follow,
    /// A sub or resub on Twitch, a membership or milestone on YouTube.
    Sub,
    /// Subs or memberships gifted, to the gifter.
    Gift,
    Cheer,
    /// A Super Chat or Super Sticker.
    SuperChat,
    /// A raid, to the raider.
    Raid,
    /// `!give`: one entry out of the giver, one into the receiver.
    Give,
    /// `!addpoints`, by a moderator.
    Add,
    /// `!setpoints`, by a moderator.
    Set,
    /// A plugin spent it.
    Spend,
    /// A plugin awarded it (a mini-game's prize, a quest's reward), its words in `note`.
    Award,
    /// Undid another entry.
    Rollback,
    /// A balance from an import.
    Import,
    /// Points staked on a prediction (#686).
    Bet,
    /// A prediction's winnings: the stake back and a share of the other side's.
    Payout,
    /// A prediction's stake given back: cancelled, or nobody called it.
    Refund,
    /// Two accounts became one wallet: one entry out of the YouTube side, one into the Twitch
    /// side, each naming the other account in `link`.
    Link,
    /// A link ended: one entry per side, both moving nothing (the balance stays on Twitch).
    Unlink,
}

/// One change to one wallet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// Ids only grow, across restarts.
    pub id: u64,
    /// Milliseconds since the Unix epoch.
    pub at_ms: u64,
    pub wallet: Wallet,
    /// How much the balance moved: what actually changed, after any clamp at zero.
    pub delta: i64,
    /// The balance after it. Worked out again on replay; what's on disk is only a note.
    #[serde(default)]
    pub balance: u64,
    pub reason: Reason,
    /// Who did it: `engine`, `api`, `plugin:<id>`, or `chat:<platform>:<user id>`.
    pub by: String,
    /// What makes it a duplicate (see the module's rules).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// A plugin's own words for a spend or an award.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// The first entry's id, on every entry of a change that touched more than one wallet (a
    /// give). A rollback of one undoes them all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<u64>,
    /// On a rollback: the entry it undid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undoes: Option<u64>,
    /// On a `link` or `unlink` entry: the other account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<Wallet>,
}

/// A viewer's last known name, for replies, `!give @name` and the leaderboard.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Name {
    pub display: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
}

/// One wallet and its balance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Row {
    pub platform: Platform,
    pub user_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
    pub balance: u64,
    /// The account this one is linked to, when it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked: Option<Linked>,
}

/// The other side of a link, as a [`Row`] shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Linked {
    pub platform: Platform,
    pub user_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// One link, as [`Points::links`] lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LinkRow {
    /// The Twitch side, where the balance is kept.
    pub home: Row,
    /// The YouTube side.
    pub other: Row,
    /// The `link` change's group id: roll it back to split the wallet again.
    pub group: u64,
}

/// What [`Points::export`] writes and [`Points::import`] reads.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Export {
    #[serde(default = "one")]
    pub version: u32,
    /// Every wallet with a balance or a name.
    #[serde(default)]
    pub balances: Vec<Row>,
    /// Every entry, oldest first. Absent: an import sets the balances, keeping the ledger.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ledger: Vec<Entry>,
}

fn one() -> u32 {
    1
}

/// What an import did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Imported {
    /// `replace`: the ledger was swapped for the file's. `balances`: balances were set,
    /// each change an `import` entry.
    pub mode: &'static str,
    pub wallets: usize,
    pub entries: usize,
    /// The old ledger, kept beside the new one on a replace.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup: Option<PathBuf>,
}

/// `[points]` in the config. Everything is off until `enabled = true`; every amount is points.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PointsConfig {
    pub enabled: bool,
    /// What replies call them: `points`, `bolts`, `solder`…
    pub name: String,
    /// Per minute live, to each viewer who chatted in the last `chat_window_minutes`.
    pub per_minute: u64,
    pub chat_window_minutes: u64,
    pub follow: u64,
    /// A sub or resub, a YouTube membership or milestone.
    pub sub: u64,
    /// To the gifter, per sub or membership gifted.
    pub gift_per_sub: u64,
    /// A cheer, per 100 bits (rounded down).
    pub per_100_bits: u64,
    /// A Super Chat or Super Sticker, per US dollar (other currencies through
    /// `[goals.rates]`; one with no rate earns nothing).
    pub per_usd: u64,
    /// A raid, to the raider.
    pub raid: u64,
    /// A raid, per viewer brought.
    pub raid_per_viewer: u64,
    /// Seconds between one viewer's commands; moderators and the broadcaster skip it.
    pub cooldown_secs: u64,
    /// Whether `!give` works.
    pub give: bool,
    /// Whether `!link` works. `!unlink` always does.
    pub link: bool,
    /// How long a `!link` code, and then its confirmation, stay good.
    pub link_minutes: u64,
    /// The most one plugin award (`points.award`) may give. `0` turns awards off.
    pub award_max: u64,
    /// The most one plugin (or token) may award in any rolling hour, all viewers together.
    /// `0` turns awards off.
    pub award_per_hour: u64,
}

impl Default for PointsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            name: "points".into(),
            per_minute: 10,
            chat_window_minutes: 10,
            follow: 50,
            sub: 500,
            gift_per_sub: 250,
            per_100_bits: 100,
            per_usd: 100,
            raid: 200,
            raid_per_viewer: 1,
            cooldown_secs: 30,
            give: true,
            link: true,
            link_minutes: 5,
            award_max: 1_000,
            award_per_hour: 10_000,
        }
    }
}

impl PointsConfig {
    /// From the config's top-level tables. A bad `[points]` is a problem and leaves points off.
    pub fn from_config(extra: &toml::Table) -> (Self, Vec<String>) {
        let Some(v) = extra.get("points") else {
            return (Self::default(), Vec::new());
        };
        match v.clone().try_into::<PointsConfig>() {
            Ok(c) => match c.check() {
                Ok(()) => (c, Vec::new()),
                Err(e) => (
                    Self::default(),
                    vec![format!("[points] {e}; points are off")],
                ),
            },
            Err(e) => (
                Self::default(),
                vec![format!("[points] {}; points are off", e.message())],
            ),
        }
    }

    fn check(&self) -> std::result::Result<(), String> {
        let name = self.name.trim();
        if name.is_empty() || name.chars().count() > 30 {
            return Err("`name` must be 1 to 30 characters".into());
        }
        if self.chat_window_minutes == 0 {
            return Err("`chat_window_minutes` must be at least 1".into());
        }
        if !(1..=60).contains(&self.link_minutes) {
            return Err("`link_minutes` must be 1 to 60".into());
        }
        let amounts = [
            self.per_minute,
            self.follow,
            self.sub,
            self.gift_per_sub,
            self.per_100_bits,
            self.per_usd,
            self.raid,
            self.raid_per_viewer,
            self.award_max,
            self.award_per_hour,
        ];
        if amounts.iter().any(|a| *a > 1_000_000) {
            return Err("an amount is over 1000000".into());
        }
        Ok(())
    }
}

/// A chat reply: send `text` to `platform`'s chat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Reply {
    pub platform: Platform,
    pub text: String,
}

/// What a spend (or an award: see [`Awarded`]) did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Spent {
    pub balance: u64,
    pub entry: Entry,
    /// The same `ref` was spent (or awarded) before: this is that change, and nothing changed now.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub duplicate: bool,
}

/// What an award did: the same shape as a spend's answer.
pub type Awarded = Spent;

/// How far back [`Points::award`]'s per-plugin cap looks.
pub const AWARD_WINDOW_MS: u64 = 60 * 60 * 1000;

#[derive(Debug, thiserror::Error)]
pub enum PointsError {
    #[error("not enough points: the balance is {balance}")]
    Insufficient { balance: u64 },
    #[error("{0}")]
    Invalid(String),
    #[error("no ledger entry {0}")]
    NoEntry(u64),
    #[error("entry {0} was already rolled back")]
    AlreadyRolledBack(u64),
    #[error("entry {0} is a rollback; it can't be rolled back")]
    IsRollback(u64),
    /// A link that can't be made or undone as asked: already linked, not linked, gone.
    #[error("{0}")]
    Link(String),
    /// An award refused because points are off, or awards are (`award_max` or
    /// `award_per_hour` is 0).
    #[error("{0}")]
    Off(String),
    /// An award that would take its plugin over `award_per_hour`.
    #[error(
        "over the award cap: {by} has awarded {used} of {cap} in the last hour, so {left} more \
         can go out now"
    )]
    Cap {
        by: String,
        used: u64,
        cap: u64,
        left: u64,
        /// When the oldest award in the window ages out, in milliseconds from now.
        retry_in_ms: u64,
    },
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

type Result<T> = std::result::Result<T, PointsError>;

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> PointsError + '_ {
    move |source| PointsError::Io {
        path: path.to_owned(),
        source,
    }
}

fn invalid(m: impl Into<String>) -> PointsError {
    PointsError::Invalid(m.into())
}

/// One line of the ledger file.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
enum Line {
    /// One change: every entry lands or none does.
    Change { entries: Vec<Entry> },
    /// A minute of watch points: `amount` to each wallet, ids from `first` in order.
    Watch {
        first: u64,
        at_ms: u64,
        amount: u64,
        wallets: Vec<Wallet>,
    },
    /// A viewer's name, when it's new or changed.
    Name { wallet: Wallet, name: Name },
}

/// What [`Points::open`] found on disk.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Replay {
    pub entries: usize,
    pub wallets: usize,
    /// Lines that weren't valid: a torn write from a crash, or a hand edit. Skipped.
    pub skipped_lines: usize,
}

/// The ledger and everything worked out from it.
#[derive(Debug, Default, Clone)]
struct Book {
    entries: Vec<Entry>,
    balances: HashMap<Wallet, u64>,
    names: HashMap<Wallet, Name>,
    /// `(platform, lower-case login or display)` → wallet, for `!give @name`.
    by_name: HashMap<(Platform, String), Wallet>,
    keys: HashMap<String, u64>,
    undone: HashSet<u64>,
    /// Both sides of every link: account → (the other account, the link's group id).
    links: HashMap<Wallet, (Wallet, u64)>,
    next_id: u64,
}

impl Book {
    fn new() -> Self {
        Self {
            next_id: 1,
            ..Self::default()
        }
    }

    fn balance(&self, w: &Wallet) -> u64 {
        self.balances.get(w).copied().unwrap_or(0)
    }

    /// The wallet an account's points live in: the Twitch side of a link, else itself.
    fn home(&self, w: &Wallet) -> Wallet {
        match self.links.get(w) {
            Some((other, _)) if other.platform < w.platform => other.clone(),
            _ => w.clone(),
        }
    }

    /// The other side of `w`'s link, as a row shows it.
    fn linked(&self, w: &Wallet) -> Option<Linked> {
        let (o, _) = self.links.get(w)?;
        Some(Linked {
            platform: o.platform,
            user_id: o.user_id.clone(),
            name: self.names.get(o).map(|n| n.display.clone()),
        })
    }

    fn row(&self, w: &Wallet) -> Row {
        let n = self.names.get(w);
        Row {
            platform: w.platform,
            user_id: w.user_id.clone(),
            name: n.map(|n| n.display.clone()),
            login: n.and_then(|n| n.login.clone()),
            balance: self.balance(w),
            linked: self.linked(w),
        }
    }

    /// Applies an entry, setting its `balance`. The delta was checked when it was made; on
    /// replay a bad one is clamped rather than refused.
    fn apply(&mut self, mut e: Entry) {
        let before = self.balance(&e.wallet);
        let after = (before as i128 + e.delta as i128).clamp(0, MAX_AMOUNT as i128) as u64;
        e.delta = (after as i128 - before as i128) as i64;
        e.balance = after;
        self.balances.insert(e.wallet.clone(), after);
        self.next_id = self.next_id.max(e.id + 1);
        if let Some(k) = &e.key {
            self.keys.entry(k.clone()).or_insert(e.id);
        }
        if let Some(u) = e.undoes {
            self.undone.insert(u);
        }
        match e.reason {
            Reason::Link => {
                if let Some(o) = &e.link {
                    let group = e.group.unwrap_or(e.id);
                    self.links.insert(e.wallet.clone(), (o.clone(), group));
                }
            }
            Reason::Unlink => {
                self.links.remove(&e.wallet);
            }
            // Rolling back a link ends it, a side per entry.
            Reason::Rollback
                if e.undoes
                    .and_then(|u| self.entry(u))
                    .is_some_and(|t| t.reason == Reason::Link) =>
            {
                self.links.remove(&e.wallet);
            }
            _ => {}
        }
        self.entries.push(e);
    }

    fn name(&mut self, w: Wallet, n: Name) {
        for key in [Some(n.display.as_str()), n.login.as_deref()]
            .into_iter()
            .flatten()
        {
            let k = key.trim_start_matches('@').to_lowercase();
            if !k.is_empty() {
                self.by_name.insert((w.platform, k), w.clone());
            }
        }
        self.names.insert(w, n);
    }

    fn line(&mut self, line: Line) {
        match line {
            Line::Change { entries } => {
                for e in entries {
                    self.apply(e);
                }
            }
            Line::Watch {
                first,
                at_ms,
                amount,
                wallets,
            } => {
                for (i, w) in wallets.into_iter().enumerate() {
                    self.apply(Entry {
                        id: first + i as u64,
                        at_ms,
                        wallet: w,
                        delta: amount as i64,
                        balance: 0,
                        reason: Reason::Watch,
                        by: "engine".into(),
                        key: None,
                        note: None,
                        group: None,
                        undoes: None,
                        link: None,
                    });
                }
            }
            Line::Name { wallet, name } => self.name(wallet, name),
        }
    }

    fn entry(&self, id: u64) -> Option<&Entry> {
        self.entries
            .binary_search_by_key(&id, |e| e.id)
            .ok()
            .map(|i| &self.entries[i])
    }

    fn rows(&self) -> Vec<Row> {
        let mut wallets: Vec<&Wallet> = self.balances.keys().collect();
        wallets.extend(
            self.names
                .keys()
                .filter(|w| !self.balances.contains_key(*w)),
        );
        let mut rows: Vec<Row> = wallets.into_iter().map(|w| self.row(w)).collect();
        rows.sort_by(|a, b| {
            b.balance
                .cmp(&a.balance)
                .then_with(|| a.platform.cmp(&b.platform))
                .then_with(|| a.user_id.cmp(&b.user_id))
        });
        rows
    }
}

/// A chatter this engine saw: when they last chatted, and whether they're the broadcaster.
#[derive(Debug, Clone, Copy)]
struct Seen {
    at_ms: u64,
    broadcaster: bool,
}

/// A `!link` code waiting to be used: who asked for it, until when, and who claimed it from
/// the other platform (then it waits for the asker's `!link confirm`).
#[derive(Debug, Clone)]
struct Pending {
    from: Wallet,
    expires_ms: u64,
    claim: Option<Wallet>,
}

/// The points store: the ledger on disk and the balances worked out from it.
pub struct Points {
    path: PathBuf,
    file: Option<File>,
    config: PointsConfig,
    rates: Rates,
    book: Book,
    seen: HashMap<Wallet, Seen>,
    commands: HashMap<Wallet, u64>,
    /// `!link` codes in flight, by code. Memory only: a restart drops them.
    codes: HashMap<String, Pending>,
    /// When the next minute of watch points is due, while live.
    next_minute_ms: Option<u64>,
    replay: Replay,
}

impl Points {
    /// Opens (creating its folder if needed) the ledger at `path` and replays it.
    pub fn open(path: impl Into<PathBuf>, config: PointsConfig, rates: Rates) -> Result<Self> {
        let path = path.into();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(io(dir))?;
        }
        let (book, replay, torn) = match std::fs::read(&path) {
            Ok(bytes) => {
                let (book, replay) = replay_bytes(&bytes);
                (book, replay, bytes.last().is_some_and(|&b| b != b'\n'))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                (Book::new(), Replay::default(), false)
            }
            Err(e) => return Err(io(&path)(e)),
        };
        let mut p = Self {
            path,
            file: None,
            config,
            rates,
            book,
            seen: HashMap::new(),
            commands: HashMap::new(),
            codes: HashMap::new(),
            next_minute_ms: None,
            replay,
        };
        if torn {
            // A torn last line stays on a line of its own, so it's the only one lost.
            p.file()?.write_all(b"\n").map_err(io(&p.path))?;
        }
        Ok(p)
    }

    /// What the last [`Points::open`] found on disk.
    pub fn replay(&self) -> &Replay {
        &self.replay
    }

    pub fn config(&self) -> &PointsConfig {
        &self.config
    }

    pub fn enabled(&self) -> bool {
        self.config.enabled
    }

    fn file(&mut self) -> Result<&mut File> {
        if self.file.is_none() {
            let f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
                .map_err(io(&self.path))?;
            self.file = Some(f);
        }
        Ok(self.file.as_mut().expect("just opened"))
    }

    /// Writes one line, then applies it.
    fn commit(&mut self, line: Line) -> Result<()> {
        let mut buf = serde_json::to_vec(&line).expect("a ledger line always serializes");
        buf.push(b'\n');
        let path = self.path.clone();
        let f = self.file()?;
        f.write_all(&buf).map_err(io(&path))?;
        f.sync_data().map_err(io(&path))?;
        self.book.line(line);
        Ok(())
    }

    /// Writes one change and returns its entries as applied.
    fn change(&mut self, entries: Vec<Entry>) -> Result<Vec<Entry>> {
        let n = entries.len();
        self.commit(Line::Change { entries })?;
        Ok(self.book.entries[self.book.entries.len() - n..].to_vec())
    }

    fn entry(&self, wallet: &Wallet, delta: i64, reason: Reason, by: &str, now_ms: u64) -> Entry {
        Entry {
            id: self.book.next_id,
            at_ms: now_ms,
            wallet: wallet.clone(),
            delta,
            balance: 0,
            reason,
            by: by.to_owned(),
            key: None,
            note: None,
            group: None,
            undoes: None,
            link: None,
        }
    }

    /// An account's balance: its wallet's, which for a linked account is the shared one.
    pub fn balance(&self, w: &Wallet) -> u64 {
        self.book.balance(&self.book.home(w))
    }

    /// The wallet an account's points live in: the Twitch side when it's linked, else itself.
    pub fn home(&self, w: &Wallet) -> Wallet {
        self.book.home(w)
    }

    /// The account `w` is linked to, if it is.
    pub fn linked_to(&self, w: &Wallet) -> Option<&Wallet> {
        self.book.links.get(w).map(|(o, _)| o)
    }

    pub fn name(&self, w: &Wallet) -> Option<&Name> {
        self.book.names.get(w)
    }

    /// One account as a row: its own ids and name, with the balance it can spend (the shared
    /// one, when it's linked) and the account it's linked to.
    pub fn row(&self, w: &Wallet) -> Row {
        let mut r = self.book.row(w);
        r.balance = self.balance(w);
        r
    }

    /// Every account, most points first. A linked pair's balance is on its Twitch row; the
    /// YouTube row shows 0 and names the Twitch account in `linked`.
    pub fn balances(&self) -> Vec<Row> {
        self.book.rows()
    }

    /// The top `limit` wallets with points, on one platform or both. A linked pair is one row
    /// (its Twitch side, with the YouTube side in `linked`), on either platform's board, under
    /// the Twitch name or, when there isn't one, the YouTube name.
    pub fn leaderboard(&self, platform: Option<Platform>, limit: usize) -> Vec<Row> {
        self.book
            .rows()
            .into_iter()
            .filter(|r| {
                r.balance > 0
                    && self.book.home(&Wallet::new(r.platform, &r.user_id))
                        == Wallet::new(r.platform, &r.user_id)
            })
            .filter(|r| {
                platform.is_none_or(|p| {
                    p == r.platform || r.linked.as_ref().is_some_and(|l| l.platform == p)
                })
            })
            .map(|mut r| {
                if r.name.is_none() {
                    r.name = r.linked.as_ref().and_then(|l| l.name.clone());
                }
                r
            })
            .take(limit)
            .collect()
    }

    /// Every link, oldest first.
    pub fn links(&self) -> Vec<LinkRow> {
        let mut out: Vec<LinkRow> = self
            .book
            .links
            .iter()
            .filter(|(w, (o, _))| o.platform > w.platform)
            .map(|(w, (o, g))| LinkRow {
                home: self.book.row(w),
                other: self.book.row(o),
                group: *g,
            })
            .collect();
        out.sort_by_key(|l| l.group);
        out
    }

    /// Ledger entries, oldest first: one wallet's or all, after id `since`, the last `limit`.
    pub fn ledger(&self, wallet: Option<&Wallet>, since: Option<u64>, limit: usize) -> Vec<Entry> {
        let picked: Vec<&Entry> = self
            .book
            .entries
            .iter()
            .filter(|e| since.is_none_or(|s| e.id > s))
            .filter(|e| wallet.is_none_or(|w| &e.wallet == w))
            .collect();
        let skip = picked.len().saturating_sub(limit);
        picked[skip..].iter().map(|e| (*e).clone()).collect()
    }

    /// The wallet a name points at on `platform`: a login or display name, `@` optional.
    pub fn find(&self, platform: Platform, name: &str) -> Option<Wallet> {
        let k = name.trim_start_matches('@').to_lowercase();
        self.book.by_name.get(&(platform, k)).cloned()
    }

    /// Remembers a viewer's name if it's new or changed.
    fn learn(&mut self, w: &Wallet, name: Name) -> Result<()> {
        if self.book.names.get(w) == Some(&name) || name.display.is_empty() {
            return Ok(());
        }
        self.commit(Line::Name {
            wallet: w.clone(),
            name,
        })
    }

    // ---- earning ----------------------------------------------------------------------

    /// Who chatted, from the stream's chatter counts after an engine restart: each wallet,
    /// when it last chatted, and whether it's the broadcaster. A newer time already in memory
    /// wins. Pays nothing by itself; the window and the minute work as for a message seen live.
    pub fn restore_chatters(&mut self, chatters: impl IntoIterator<Item = (Wallet, u64, bool)>) {
        if !self.config.enabled {
            return;
        }
        for (wallet, at_ms, broadcaster) in chatters {
            let s = self
                .seen
                .entry(wallet)
                .or_insert(Seen { at_ms, broadcaster });
            if at_ms > s.at_ms {
                *s = Seen {
                    at_ms,
                    broadcaster: broadcaster || s.broadcaster,
                };
            }
        }
    }

    /// Pays a minute of watch points when one is due: `live` says whether the stream is on air.
    /// The first minute is due a minute after going live; a minute missed (a stall) isn't paid
    /// later. Returns how many wallets were paid.
    pub fn tick(&mut self, now_ms: u64, live: bool) -> Result<usize> {
        if !self.config.enabled || !live {
            self.next_minute_ms = None;
            return Ok(0);
        }
        let Some(due) = self.next_minute_ms else {
            self.next_minute_ms = Some(now_ms + 60_000);
            return Ok(0);
        };
        if now_ms < due {
            return Ok(0);
        }
        let mut next = due + 60_000;
        while next <= now_ms {
            next += 60_000;
        }
        self.next_minute_ms = Some(next);
        let window = self.config.chat_window_minutes * 60_000;
        // A linked viewer chatting on both platforms is one wallet, paid once.
        let mut wallets: Vec<Wallet> = self
            .seen
            .iter()
            .filter(|(_, s)| !s.broadcaster && s.at_ms + window >= now_ms)
            .map(|(w, _)| self.book.home(w))
            .collect();
        // Forget chatters long gone, so the map doesn't grow all stream.
        self.seen.retain(|_, s| s.at_ms + window >= now_ms);
        let amount = self.config.per_minute;
        if wallets.is_empty() || amount == 0 {
            return Ok(0);
        }
        wallets.sort();
        wallets.dedup();
        let n = wallets.len();
        self.commit(Line::Watch {
            first: self.book.next_id,
            at_ms: now_ms,
            amount,
            wallets,
        })?;
        Ok(n)
    }

    /// What a stream event earns, and for which wallet: `None` for one that earns nothing (a
    /// test, a refund, a gifted sub's recipient, an anonymous or external one, a kind with no
    /// bonus, a bonus set to 0).
    pub fn earning(&self, e: &StreamEvent) -> Option<(Wallet, Reason, u64)> {
        if e.test || e.refund || e.gifted || e.user.anonymous {
            return None;
        }
        let platform = match e.platform {
            stream_events::Platform::Twitch => Platform::Twitch,
            stream_events::Platform::Youtube => Platform::Youtube,
            stream_events::Platform::External => return None,
        };
        let user_id = e.user.id.as_deref().filter(|id| !id.is_empty())?;
        let c = &self.config;
        let (reason, amount) = match e.kind {
            Kind::Follow => (Reason::Follow, c.follow),
            Kind::Sub | Kind::Resub | Kind::Member | Kind::MemberMilestone => (Reason::Sub, c.sub),
            Kind::Gift | Kind::MemberGift => {
                let n = match &e.amount {
                    Some(Amount::Subs { count, .. }) => u64::from(*count),
                    _ => 1,
                };
                (Reason::Gift, c.gift_per_sub.saturating_mul(n))
            }
            Kind::Cheer => match &e.amount {
                Some(Amount::Bits { bits }) => {
                    (Reason::Cheer, bits.saturating_mul(c.per_100_bits) / 100)
                }
                _ => return None,
            },
            Kind::SuperChat | Kind::SuperSticker => {
                let cents = e.usd_cents.or_else(|| match &e.amount {
                    Some(Amount::Money { micros, currency }) => {
                        self.rates.usd_cents(*micros, currency)
                    }
                    _ => None,
                })?;
                (Reason::SuperChat, cents.saturating_mul(c.per_usd) / 100)
            }
            Kind::Raid => {
                let viewers = match &e.amount {
                    Some(Amount::Viewers { viewers }) => *viewers,
                    _ => 0,
                };
                (
                    Reason::Raid,
                    c.raid
                        .saturating_add(viewers.saturating_mul(c.raid_per_viewer)),
                )
            }
            _ => return None,
        };
        let amount = amount.min(MAX_AMOUNT);
        (amount > 0).then(|| (Wallet::new(platform, user_id), reason, amount))
    }

    /// Pays a stream event's bonus, once: a repeat of the same platform event pays nothing.
    pub fn on_event(&mut self, e: &StreamEvent, now_ms: u64) -> Result<Option<Entry>> {
        if !self.config.enabled {
            return Ok(None);
        }
        let Some((wallet, reason, amount)) = self.earning(e) else {
            return Ok(None);
        };
        let key = match &e.platform_id {
            Some(pid) => format!(
                "event:{}:{pid}",
                match wallet.platform {
                    Platform::Twitch => "twitch",
                    Platform::Youtube => "youtube",
                }
            ),
            // No platform id: the engine's own id, which a redelivery can't repeat anyway.
            None => format!("event-id:{}", e.id),
        };
        if self.book.keys.contains_key(&key) {
            return Ok(None);
        }
        if !e.user.display.is_empty() {
            self.learn(
                &wallet,
                Name {
                    display: e.user.display.clone(),
                    login: e.user.login.clone(),
                },
            )?;
        }
        let home = self.book.home(&wallet);
        let mut entry = self.entry(&home, amount as i64, reason, "engine", now_ms);
        entry.key = Some(key);
        Ok(self.change(vec![entry])?.pop())
    }

    // ---- chat -------------------------------------------------------------------------

    /// A chat message: remembers who chatted (for watch points) and their name, and answers a
    /// points command. Returns the replies to send: usually one, on the platform the command
    /// came from; a `!link` step also tells the other platform's side.
    pub fn on_chat(&mut self, m: &ChatMessage, now_ms: u64) -> Result<Vec<Reply>> {
        // A system line (a raid notice, a mode change) isn't the viewer talking.
        if !self.config.enabled || m.kind == crate::chat::Kind::System {
            return Ok(Vec::new());
        }
        let wallet = Wallet::new(m.platform, &m.user.id);
        let roles = &m.user.roles;
        let broadcaster = roles.iter().any(|r| r == "broadcaster");
        let moderator = broadcaster || roles.iter().any(|r| r == "moderator");
        self.seen.insert(
            wallet.clone(),
            Seen {
                at_ms: now_ms,
                broadcaster,
            },
        );
        self.learn(
            &wallet,
            Name {
                display: m.user.display.clone(),
                login: m.user.login.clone(),
            },
        )?;
        let text: String = m
            .parts
            .iter()
            .filter_map(|p| match p {
                Part::Text { text } => Some(text.as_str()),
                Part::Emote { .. } => None,
            })
            .collect::<Vec<_>>()
            .join(" ");
        let Some(cmd) = Command::parse(&text) else {
            return Ok(Vec::new());
        };
        // Confirming a link is the last step of one; the cooldown from `!link` mustn't eat it.
        let confirming = matches!(&cmd, Command::Link(Some(a)) if is_confirm(a))
            && self
                .codes
                .values()
                .any(|p| p.from == wallet && p.claim.is_some() && p.expires_ms > now_ms);
        if !moderator && !confirming {
            let cooldown = self.config.cooldown_secs * 1000;
            if let Some(last) = self.commands.get(&wallet)
                && now_ms < last + cooldown
            {
                return Ok(Vec::new());
            }
        }
        self.commands.insert(wallet.clone(), now_ms);
        let who = format!("@{}", m.user.display.trim_start_matches('@'));
        if let Command::Link(arg) = cmd {
            return self.link_command(arg, &wallet, &who, now_ms);
        }
        let text = self.command(cmd, &wallet, &who, moderator, now_ms)?;
        Ok(text
            .map(|text| Reply {
                platform: m.platform,
                text,
            })
            .into_iter()
            .collect())
    }

    /// `@Name` for an account the engine knows a name for, else `fallback`.
    fn shown(&self, w: &Wallet, fallback: &str) -> String {
        self.name(w)
            .map(|n| format!("@{}", n.display.trim_start_matches('@')))
            .unwrap_or_else(|| fallback.to_owned())
    }

    /// `!link`, `!link <code>` and `!link confirm`.
    fn link_command(
        &mut self,
        arg: Option<String>,
        me: &Wallet,
        who: &str,
        now_ms: u64,
    ) -> Result<Vec<Reply>> {
        if !self.config.link {
            return Ok(Vec::new());
        }
        let here = me.platform;
        let there = other_platform(here);
        let window = self.config.link_minutes * 60_000;
        let mins = self.config.link_minutes;
        let reply = |text: String| Reply {
            platform: here,
            text,
        };
        self.codes.retain(|_, p| p.expires_ms > now_ms);
        if let Some(o) = self.linked_to(me).cloned()
            && !arg.as_deref().is_some_and(is_confirm)
        {
            return Ok(vec![reply(format!(
                "{who}: you're already linked to {} on {}. !unlink first.",
                self.shown(&o, "an account"),
                label(o.platform)
            ))]);
        }
        match arg {
            None => {
                self.codes.retain(|_, p| &p.from != me);
                let code = loop {
                    let c = new_code();
                    if !self.codes.contains_key(&c) {
                        break c;
                    }
                };
                self.codes.insert(
                    code.clone(),
                    Pending {
                        from: me.clone(),
                        expires_ms: now_ms + window,
                        claim: None,
                    },
                );
                Ok(vec![reply(format!(
                    "{who}: to share one wallet with your {} account, type !link {code} in {} \
                     chat within {mins} minutes.",
                    label(there),
                    label(there)
                ))])
            }
            Some(a) if is_confirm(&a) => {
                let found = self
                    .codes
                    .iter()
                    .find(|(_, p)| &p.from == me && p.claim.is_some())
                    .map(|(c, p)| (c.clone(), p.claim.clone().expect("checked")));
                let Some((code, claim)) = found else {
                    return Ok(vec![reply(format!(
                        "{who}: there's no link to confirm. Type !link to start one."
                    ))]);
                };
                self.codes.remove(&code);
                let by = format!("chat:{}:{}", here.as_str(), me.user_id);
                match self.link(me, &claim, &by, now_ms) {
                    Ok(_) => {
                        let unit = &self.config.name;
                        let total = grouped(self.balance(me));
                        Ok(vec![
                            reply(format!(
                                "{who}: linked with {} on {}. One wallet, {total} {unit}.",
                                self.shown(&claim, "your account"),
                                label(claim.platform)
                            )),
                            Reply {
                                platform: claim.platform,
                                text: format!(
                                    "{}: linked with {who} on {}. One wallet, {total} {unit}.",
                                    self.shown(&claim, "you"),
                                    label(here)
                                ),
                            },
                        ])
                    }
                    Err(PointsError::Link(why)) => Ok(vec![reply(format!("{who}: {why}"))]),
                    Err(e) => Err(e),
                }
            }
            Some(a) => {
                let code = a.to_uppercase();
                let again = format!("Type !link in {} chat for a new one.", label(there));
                let Some(p) = self.codes.get(&code).cloned() else {
                    return Ok(vec![reply(format!(
                        "{who}: that code isn't one I know, or it ran out. {again}"
                    ))]);
                };
                if p.from.platform == here {
                    return Ok(vec![reply(format!(
                        "{who}: type that code in {} chat, not here.",
                        label(there)
                    ))]);
                }
                match &p.claim {
                    Some(c) if c == me => {
                        return Ok(vec![reply(format!(
                            "{who}: got it already. Now type !link confirm in {} chat.",
                            label(there)
                        ))]);
                    }
                    Some(_) => {
                        return Ok(vec![reply(format!(
                            "{who}: that code was used already. {again}"
                        ))]);
                    }
                    None => {}
                }
                if let Some(o) = self.linked_to(&p.from).cloned() {
                    self.codes.remove(&code);
                    return Ok(vec![reply(format!(
                        "{who}: that account is already linked to {} on {}.",
                        self.shown(&o, "an account"),
                        label(o.platform)
                    ))]);
                }
                let pending = self.codes.get_mut(&code).expect("found above");
                pending.claim = Some(me.clone());
                pending.expires_ms = now_ms + window;
                let asker = self.shown(&p.from, "you");
                Ok(vec![
                    reply(format!(
                        "{who}: nearly there. Now type !link confirm in {} chat within {mins} \
                         minutes.",
                        label(there)
                    )),
                    Reply {
                        platform: p.from.platform,
                        text: format!(
                            "{asker}: {} on {} wants to share your wallet. If that's you, type \
                             !link confirm within {mins} minutes.",
                            who,
                            label(here)
                        ),
                    },
                ])
            }
        }
    }

    fn command(
        &mut self,
        cmd: Command,
        me: &Wallet,
        who: &str,
        moderator: bool,
        now_ms: u64,
    ) -> Result<Option<String>> {
        let unit = self.config.name.clone();
        let by = format!("chat:{}:{}", me.platform.as_str(), me.user_id);
        let shown = |p: &Self, w: &Wallet, fallback: &str| -> String { p.shown(w, fallback) };
        Ok(Some(match cmd {
            Command::Link(_) => return Ok(None),
            Command::Unlink(None) => match self.linked_to(me).cloned() {
                None => format!("{who}: you're not linked to another account."),
                Some(o) => {
                    let gone = shown(self, &o, "your other account");
                    self.unlink(me, &by, now_ms)?;
                    format!(
                        "{who}: unlinked from {gone} on {}. The {unit} stay with the Twitch \
                         account.",
                        label(o.platform)
                    )
                }
            },
            Command::Unlink(Some(_)) if !moderator => return Ok(None),
            Command::Unlink(Some(name)) => {
                let Some(w) = self.find(me.platform, &name) else {
                    return Ok(Some(format!("{who}: I don't know {} yet.", at(&name))));
                };
                let Some(o) = self.linked_to(&w).cloned() else {
                    return Ok(Some(format!(
                        "{who}: {} isn't linked to another account.",
                        shown(self, &w, &name)
                    )));
                };
                self.unlink(&w, &by, now_ms)?;
                format!(
                    "{who}: {} is unlinked from {} on {}.",
                    shown(self, &w, &name),
                    shown(self, &o, "their other account"),
                    label(o.platform)
                )
            }
            Command::Points(None) => format!("{who} has {} {unit}.", grouped(self.balance(me))),
            Command::Points(Some(name)) => match self.find(me.platform, &name) {
                Some(w) => format!(
                    "{} has {} {unit}.",
                    shown(self, &w, &name),
                    grouped(self.balance(&w))
                ),
                None => format!("{who}: I don't know {} yet.", at(&name)),
            },
            Command::Give(name, n) => {
                if !self.config.give {
                    return Ok(None);
                }
                let Some(n) = n.filter(|n| *n > 0 && *n as u64 <= MAX_AMOUNT) else {
                    return Ok(Some(format!("{who}: !give <name> <{unit}>")));
                };
                let Some(to) = self.find(me.platform, &name) else {
                    return Ok(Some(format!("{who}: I don't know {} yet.", at(&name))));
                };
                if self.book.home(&to) == self.book.home(me) {
                    return Ok(Some(format!("{who}: you can't give {unit} to yourself.")));
                }
                match self.transfer(me, &to, n as u64, &by, now_ms) {
                    Ok(_) => format!(
                        "{who} gave {} {unit} to {}.",
                        grouped(n as u64),
                        shown(self, &to, &name)
                    ),
                    Err(PointsError::Insufficient { balance }) => {
                        format!("{who}: you only have {} {unit}.", grouped(balance))
                    }
                    Err(e) => return Err(e),
                }
            }
            Command::Add(name, n) | Command::Set(name, n) if !moderator => {
                let _ = (name, n);
                return Ok(None);
            }
            Command::Add(name, n) => {
                let Some(n) = n.filter(|n| n.unsigned_abs() <= MAX_AMOUNT && *n != 0) else {
                    return Ok(Some(format!("{who}: !addpoints <name> <{unit}>")));
                };
                let Some(named) = self.find(me.platform, &name) else {
                    return Ok(Some(format!("{who}: I don't know {} yet.", at(&name))));
                };
                let w = self.book.home(&named);
                let balance = self.balance(&w);
                if n < 0 && n.unsigned_abs() > balance {
                    return Ok(Some(format!(
                        "{who}: {} only has {} {unit}.",
                        shown(self, &w, &name),
                        grouped(balance)
                    )));
                }
                if n > 0 && balance + n as u64 > MAX_AMOUNT {
                    return Ok(Some(format!(
                        "{who}: that's more {unit} than a wallet holds."
                    )));
                }
                let e = self.entry(&w, n, Reason::Add, &by, now_ms);
                let e = self.change(vec![e])?.remove(0);
                format!(
                    "{} now has {} {unit}.",
                    shown(self, &named, &name),
                    grouped(e.balance)
                )
            }
            Command::Set(name, n) => {
                let Some(n) = n.filter(|n| *n >= 0 && *n as u64 <= MAX_AMOUNT) else {
                    return Ok(Some(format!("{who}: !setpoints <name> <{unit}>")));
                };
                let Some(named) = self.find(me.platform, &name) else {
                    return Ok(Some(format!("{who}: I don't know {} yet.", at(&name))));
                };
                let w = self.book.home(&named);
                let delta = n - self.balance(&w) as i64;
                let e = self.entry(&w, delta, Reason::Set, &by, now_ms);
                let e = self.change(vec![e])?.remove(0);
                format!(
                    "{} now has {} {unit}.",
                    shown(self, &named, &name),
                    grouped(e.balance)
                )
            }
        }))
    }

    /// Moves `n` points from `from` to `to` in one line: both entries or neither. Linked
    /// accounts resolve to their shared wallet first.
    pub fn transfer(
        &mut self,
        from: &Wallet,
        to: &Wallet,
        n: u64,
        by: &str,
        now_ms: u64,
    ) -> Result<Vec<Entry>> {
        let (from, to) = (&self.book.home(from), &self.book.home(to));
        if n == 0 || n > MAX_AMOUNT {
            return Err(invalid(format!("an amount must be 1 to {MAX_AMOUNT}")));
        }
        if from == to {
            return Err(invalid("a give needs two wallets"));
        }
        let balance = self.balance(from);
        if balance < n {
            return Err(PointsError::Insufficient { balance });
        }
        if self.balance(to) + n > MAX_AMOUNT {
            return Err(invalid("that's more than a wallet holds"));
        }
        let mut out = self.entry(from, -(n as i64), Reason::Give, by, now_ms);
        let mut into = self.entry(to, n as i64, Reason::Give, by, now_ms);
        into.id = out.id + 1;
        out.group = Some(out.id);
        into.group = Some(out.id);
        self.change(vec![out, into])
    }

    // ---- spending ---------------------------------------------------------------------

    /// Spends `amount` from `wallet`, atomically: refused, with nothing changed, if the
    /// balance is short. `by` is who's spending (`plugin:<id>`); with a `reference`, a second
    /// spend with the same one is the first spend again, not a new one.
    pub fn spend(
        &mut self,
        wallet: &Wallet,
        amount: u64,
        by: &str,
        note: Option<String>,
        reference: Option<&str>,
        now_ms: u64,
    ) -> Result<Spent> {
        if amount == 0 || amount > MAX_AMOUNT {
            return Err(invalid(format!("`amount` must be 1 to {MAX_AMOUNT}")));
        }
        if wallet.user_id.is_empty() || wallet.user_id.len() > 100 {
            return Err(invalid("`user_id` must be 1 to 100 characters"));
        }
        if note.as_ref().is_some_and(|n| n.chars().count() > MAX_NOTE) {
            return Err(invalid(format!(
                "`note` is longer than {MAX_NOTE} characters"
            )));
        }
        let key = match reference {
            Some(r) if r.is_empty() || r.chars().count() > MAX_REF => {
                return Err(invalid(format!("`ref` must be 1 to {MAX_REF} characters")));
            }
            Some(r) => Some(format!("spend:{by}:{r}")),
            None => None,
        };
        if let Some(id) = key.as_ref().and_then(|k| self.book.keys.get(k)) {
            let entry = self.book.entry(*id).cloned().expect("a key names an entry");
            return Ok(Spent {
                balance: self.balance(&entry.wallet),
                entry,
                duplicate: true,
            });
        }
        let wallet = &self.book.home(wallet);
        let balance = self.balance(wallet);
        if balance < amount {
            return Err(PointsError::Insufficient { balance });
        }
        let mut e = self.entry(wallet, -(amount as i64), Reason::Spend, by, now_ms);
        e.key = key;
        e.note = note;
        let entry = self.change(vec![e])?.remove(0);
        Ok(Spent {
            balance: entry.balance,
            entry,
            duplicate: false,
        })
    }

    // ---- awarding -----------------------------------------------------------------------

    /// What `by` has awarded in the hour before `now_ms`, and when the oldest of it ages out.
    /// Awards rolled back since still count: the cap is about what a plugin tried to print.
    pub fn awarded(&self, by: &str, now_ms: u64) -> (u64, Option<u64>) {
        let since = now_ms.saturating_sub(AWARD_WINDOW_MS);
        let mut used = 0u64;
        let mut oldest = None;
        // Newest first; the ledger's in time order, so stop at the first one outside the hour.
        for e in self.book.entries.iter().rev() {
            if e.at_ms <= since {
                break;
            }
            if e.reason == Reason::Award && e.by == by && e.delta > 0 {
                used = used.saturating_add(e.delta as u64);
                oldest = Some(e.at_ms);
            }
        }
        (used, oldest)
    }

    /// Awards `amount` new points to `wallet` from a plugin: a mini-game's prize, a quest's
    /// reward. `by` is who's awarding (`plugin:<id>`), `reason` their words for it (kept as the
    /// entry's `note`). Refused, with nothing changed, when points are off, when `amount` is 0
    /// or over `award_max`, or when it would take `by` over `award_per_hour` in the last hour.
    /// A viewer with no wallet yet gets one; a linked account's award lands in the shared
    /// wallet. With a `reference`, a second award with the same one is the first again.
    pub fn award(
        &mut self,
        wallet: &Wallet,
        amount: u64,
        by: &str,
        reason: &str,
        reference: Option<&str>,
        now_ms: u64,
    ) -> Result<Awarded> {
        if wallet.user_id.is_empty() || wallet.user_id.len() > 100 {
            return Err(invalid("`user_id` must be 1 to 100 characters"));
        }
        let reason = reason.trim();
        if reason.is_empty() || reason.chars().count() > MAX_NOTE {
            return Err(invalid(format!(
                "`reason` must be 1 to {MAX_NOTE} characters"
            )));
        }
        let key = match reference {
            Some(r) if r.is_empty() || r.chars().count() > MAX_REF => {
                return Err(invalid(format!("`ref` must be 1 to {MAX_REF} characters")));
            }
            Some(r) => Some(format!("award:{by}:{r}")),
            None => None,
        };
        // A retry of an award that landed answers it again, caps or not.
        if let Some(id) = key.as_ref().and_then(|k| self.book.keys.get(k)) {
            let entry = self.book.entry(*id).cloned().expect("a key names an entry");
            return Ok(Spent {
                balance: self.balance(&entry.wallet),
                entry,
                duplicate: true,
            });
        }
        let c = &self.config;
        if !c.enabled {
            return Err(PointsError::Off("points are off on this engine".into()));
        }
        if c.award_max == 0 || c.award_per_hour == 0 {
            return Err(PointsError::Off(
                "awards are off ([points] award_max or award_per_hour is 0)".into(),
            ));
        }
        if amount == 0 || amount > c.award_max {
            return Err(invalid(format!(
                "`amount` must be 1 to {} ([points] award_max)",
                c.award_max
            )));
        }
        let cap = c.award_per_hour;
        let (used, oldest) = self.awarded(by, now_ms);
        if used.saturating_add(amount) > cap {
            return Err(PointsError::Cap {
                by: by.to_owned(),
                used,
                cap,
                left: cap.saturating_sub(used),
                retry_in_ms: oldest.map_or(0, |at| (at + AWARD_WINDOW_MS).saturating_sub(now_ms)),
            });
        }
        let wallet = &self.book.home(wallet);
        if self.balance(wallet) + amount > MAX_AMOUNT {
            return Err(invalid("that's more than a wallet holds"));
        }
        let mut e = self.entry(wallet, amount as i64, Reason::Award, by, now_ms);
        e.key = key;
        e.note = Some(reason.to_owned());
        let entry = self.change(vec![e])?.remove(0);
        Ok(Spent {
            balance: entry.balance,
            entry,
            duplicate: false,
        })
    }

    // ---- predictions ------------------------------------------------------------------

    /// Whether an entry carries `key`.
    pub fn has_key(&self, key: &str) -> bool {
        self.book.keys.contains_key(key)
    }

    /// Every entry whose key starts with `prefix`, oldest first.
    pub fn keyed(&self, prefix: &str) -> Vec<&Entry> {
        self.book
            .entries
            .iter()
            .filter(|e| e.key.as_deref().is_some_and(|k| k.starts_with(prefix)))
            .collect()
    }

    /// Stakes `amount` from `wallet` on a prediction, atomically: refused with nothing changed
    /// when the balance is short. `key` names the bet (a repeat is refused); `note` is the side.
    pub fn bet(
        &mut self,
        wallet: &Wallet,
        amount: u64,
        by: &str,
        key: String,
        note: &str,
        now_ms: u64,
    ) -> Result<Entry> {
        if amount == 0 || amount > MAX_AMOUNT {
            return Err(invalid(format!("a bet must be 1 to {MAX_AMOUNT}")));
        }
        if self.book.keys.contains_key(&key) {
            return Err(invalid(format!("`{key}` is in the ledger already")));
        }
        let wallet = &self.book.home(wallet);
        let balance = self.balance(wallet);
        if balance < amount {
            return Err(PointsError::Insufficient { balance });
        }
        let mut e = self.entry(wallet, -(amount as i64), Reason::Bet, by, now_ms);
        e.key = Some(key);
        e.note = Some(note.to_owned());
        Ok(self.change(vec![e])?.remove(0))
    }

    /// Pays out a prediction in one line: every credit lands or none does. The first entry
    /// carries `key`, and a key already in the ledger pays nothing again (an empty list).
    /// Zero credits are left out; no credits at all writes nothing.
    pub fn settle(
        &mut self,
        credits: &[(Wallet, u64)],
        reason: Reason,
        by: &str,
        key: &str,
        note: &str,
        now_ms: u64,
    ) -> Result<Vec<Entry>> {
        if self.book.keys.contains_key(key) {
            return Ok(Vec::new());
        }
        let first = self.book.next_id;
        let n = credits.iter().filter(|(_, a)| *a > 0).count();
        let entries: Vec<Entry> = credits
            .iter()
            .filter(|(_, a)| *a > 0)
            .zip(first..)
            .map(|((w, a), id)| {
                let w = self.book.home(w);
                let mut e = self.entry(&w, (*a).min(MAX_AMOUNT) as i64, reason, by, now_ms);
                e.id = id;
                e.note = Some(note.to_owned());
                e.group = (n > 1).then_some(first);
                if id == first {
                    e.key = Some(key.to_owned());
                }
                e
            })
            .collect();
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        self.change(entries)
    }

    // ---- linking ------------------------------------------------------------------------

    /// Links two accounts on different platforms into one wallet, in one change: the YouTube
    /// side's balance moves to the Twitch side (a `link` entry on each, naming the other), and
    /// from then on both accounts resolve to the Twitch one. Refused when either is linked
    /// already. Chat gets here through `!link`; the API can link directly.
    pub fn link(&mut self, a: &Wallet, b: &Wallet, by: &str, now_ms: u64) -> Result<Vec<Entry>> {
        if a.platform == b.platform {
            return Err(invalid("a link joins a Twitch and a YouTube account"));
        }
        if a.user_id.is_empty() || b.user_id.is_empty() {
            return Err(invalid("a link needs two user ids"));
        }
        for w in [a, b] {
            if let Some(o) = self.linked_to(w) {
                return Err(PointsError::Link(format!(
                    "{} is already linked to {} on {}; unlink it first.",
                    self.shown(w, &format!("{} account {}", label(w.platform), w.user_id)),
                    self.shown(o, &o.user_id),
                    label(o.platform)
                )));
            }
        }
        let (home, other) = if a.platform < b.platform {
            (a, b)
        } else {
            (b, a)
        };
        let moved = self.book.balance(other);
        if self.book.balance(home) + moved > MAX_AMOUNT {
            return Err(invalid("together that's more than a wallet holds"));
        }
        let mut out = self.entry(other, -(moved as i64), Reason::Link, by, now_ms);
        let mut into = self.entry(home, moved as i64, Reason::Link, by, now_ms);
        into.id = out.id + 1;
        out.group = Some(out.id);
        into.group = Some(out.id);
        out.link = Some(home.clone());
        into.link = Some(other.clone());
        self.change(vec![out, into])
    }

    /// Ends `w`'s link. Nothing moves: the wallet's balance stays with the Twitch account and
    /// the YouTube one starts again from zero. To split it back the way it came in, roll back
    /// the `link` change instead.
    pub fn unlink(&mut self, w: &Wallet, by: &str, now_ms: u64) -> Result<Vec<Entry>> {
        let Some(o) = self.linked_to(w).cloned() else {
            return Err(PointsError::Link(format!(
                "{} isn't linked to another account.",
                self.shown(w, &w.user_id)
            )));
        };
        let (home, other) = if w.platform < o.platform {
            (w.clone(), o)
        } else {
            (o, w.clone())
        };
        let mut a = self.entry(&home, 0, Reason::Unlink, by, now_ms);
        let mut b = self.entry(&other, 0, Reason::Unlink, by, now_ms);
        b.id = a.id + 1;
        a.group = Some(a.id);
        b.group = Some(a.id);
        a.link = Some(other.clone());
        b.link = Some(home.clone());
        self.change(vec![a, b])
    }

    // ---- audit ------------------------------------------------------------------------

    /// Undoes entry `id` (and the rest of its change, for a give or a link) with new entries.
    /// Each entry is rolled back at most once; a balance never goes below zero. An entry on an
    /// account that's linked now is taken from the shared wallet. Rolling back a link splits
    /// the wallet as it came in and ends the link; it has to be the link that's in place.
    pub fn rollback(&mut self, id: u64, by: &str, now_ms: u64) -> Result<Vec<Entry>> {
        let target = self.book.entry(id).ok_or(PointsError::NoEntry(id))?;
        if target.reason == Reason::Rollback {
            return Err(PointsError::IsRollback(id));
        }
        if target.reason == Reason::Unlink {
            return Err(invalid(format!(
                "entry {id} is an unlink; link the accounts again instead"
            )));
        }
        let is_link = target.reason == Reason::Link;
        if is_link {
            let current = self.book.links.get(&target.wallet).map(|(_, g)| *g);
            if current != target.group && !self.book.undone.contains(&id) {
                return Err(PointsError::Link(format!(
                    "entry {id}'s link has ended already; only the link in place rolls back"
                )));
            }
        }
        let ids: Vec<u64> = match target.group {
            Some(g) => self
                .book
                .entries
                .iter()
                .filter(|e| e.group == Some(g))
                .map(|e| e.id)
                .collect(),
            None => vec![id],
        };
        if let Some(done) = ids.iter().find(|i| self.book.undone.contains(i)) {
            return Err(PointsError::AlreadyRolledBack(*done));
        }
        if is_link {
            return self.unmerge(&ids, by, now_ms);
        }
        let mut out = Vec::new();
        let first = self.book.next_id;
        // Working balances, so two entries on one wallet clamp together.
        let mut balances: HashMap<Wallet, u64> = HashMap::new();
        for (next, i) in (first..).zip(&ids) {
            let e = self.book.entry(*i).expect("listed above");
            // Out of the wallet those points live in now.
            let wallet = self.book.home(&e.wallet);
            let bal = balances
                .entry(wallet.clone())
                .or_insert_with(|| self.book.balance(&wallet));
            let after = (*bal as i128 - e.delta as i128).clamp(0, MAX_AMOUNT as i128) as u64;
            let delta = after as i64 - *bal as i64;
            *bal = after;
            out.push(Entry {
                id: next,
                at_ms: now_ms,
                wallet,
                delta,
                balance: 0,
                reason: Reason::Rollback,
                by: by.to_owned(),
                key: None,
                note: None,
                group: (ids.len() > 1).then_some(self.book.next_id),
                undoes: Some(*i),
                link: None,
            });
        }
        self.change(out)
    }

    /// Rolls back a link change (`ids`, its two entries): the Twitch side gives back what came
    /// in from YouTube, or what's left of it if some was spent, and the YouTube side gets
    /// exactly that, so a rollback never makes points. Ends the link.
    fn unmerge(&mut self, ids: &[u64], by: &str, now_ms: u64) -> Result<Vec<Entry>> {
        let entries: Vec<Entry> = ids
            .iter()
            .filter_map(|i| self.book.entry(*i).cloned())
            .collect();
        let side = |home: bool| {
            entries.iter().find(|e| {
                e.link
                    .as_ref()
                    .is_some_and(|o| (o.platform > e.wallet.platform) == home)
            })
        };
        let (Some(h), Some(o)) = (side(true), side(false)) else {
            return Err(invalid("that link change isn't whole in the ledger"));
        };
        let taken = (h.delta.max(0) as u64).min(self.book.balance(&h.wallet));
        let first = self.book.next_id;
        let mut a = self.entry(&h.wallet, -(taken as i64), Reason::Rollback, by, now_ms);
        let mut b = self.entry(&o.wallet, taken as i64, Reason::Rollback, by, now_ms);
        b.id = first + 1;
        a.group = Some(first);
        b.group = Some(first);
        a.undoes = Some(h.id);
        b.undoes = Some(o.id);
        self.change(vec![a, b])
    }

    /// Every balance and the whole ledger.
    pub fn export(&self) -> Export {
        Export {
            version: 1,
            balances: self.book.rows(),
            ledger: self.book.entries.clone(),
        }
    }

    /// Reads an export. **With a ledger** it replaces this one: the entries are replayed, the
    /// balances (when given) must match them, and the old file is kept beside the new one.
    /// **Balances alone** (another bot's export, hand-made) set each wallet to its balance with
    /// an `import` entry, keeping the ledger. Names come along either way.
    pub fn import(&mut self, x: Export, by: &str, now_ms: u64) -> Result<Imported> {
        if x.version != 1 {
            return Err(invalid(format!(
                "version {} isn't one this engine reads",
                x.version
            )));
        }
        for r in &x.balances {
            if r.user_id.is_empty() || r.user_id.len() > 100 || r.balance > MAX_AMOUNT {
                return Err(invalid(format!(
                    "balance for `{}`: a user id of 1 to 100 characters and at most \
                     {MAX_AMOUNT} points",
                    r.user_id
                )));
            }
        }
        let names: Vec<(Wallet, Name)> = x
            .balances
            .iter()
            .filter_map(|r| {
                Some((
                    Wallet::new(r.platform, &r.user_id),
                    Name {
                        display: r.name.clone().filter(|n| !n.is_empty())?,
                        login: r.login.clone(),
                    },
                ))
            })
            .collect();
        if x.ledger.is_empty() {
            let mut entries = Vec::new();
            let mut next = self.book.next_id;
            for r in &x.balances {
                let w = Wallet::new(r.platform, &r.user_id);
                // A linked account's points are on its Twitch side; its own row sets nothing.
                if self.book.home(&w) != w {
                    continue;
                }
                let delta = r.balance as i64 - self.balance(&w) as i64;
                if delta == 0 {
                    continue;
                }
                let mut e = self.entry(&w, delta, Reason::Import, by, now_ms);
                e.id = next;
                next += 1;
                entries.push(e);
            }
            for (w, n) in names {
                self.learn(&w, n)?;
            }
            let n = entries.len();
            if n > 0 {
                self.change(entries)?;
            }
            return Ok(Imported {
                mode: "balances",
                wallets: x.balances.len(),
                entries: n,
                backup: None,
            });
        }

        // A whole ledger: check it, then swap the file.
        let mut ids = HashSet::new();
        let mut last = 0;
        for e in &x.ledger {
            if e.id <= last || !ids.insert(e.id) {
                return Err(invalid("ledger ids must only grow"));
            }
            last = e.id;
            if e.delta.unsigned_abs() > MAX_AMOUNT || e.wallet.user_id.is_empty() {
                return Err(invalid(format!("entry {}: a bad amount or wallet", e.id)));
            }
        }
        let mut book = Book::new();
        let mut lines = Vec::new();
        for (w, n) in &names {
            lines.push(Line::Name {
                wallet: w.clone(),
                name: n.clone(),
            });
        }
        // Each change stays one line: a group's entries together, the rest one apiece.
        let mut i = 0;
        while i < x.ledger.len() {
            let g = x.ledger[i].group;
            let mut j = i + 1;
            while g.is_some() && j < x.ledger.len() && x.ledger[j].group == g {
                j += 1;
            }
            lines.push(Line::Change {
                entries: x.ledger[i..j].to_vec(),
            });
            i = j;
        }
        let mut buf = Vec::new();
        for l in &lines {
            buf.extend(serde_json::to_vec(l).expect("a ledger line always serializes"));
            buf.push(b'\n');
        }
        for l in lines {
            book.line(l);
        }
        if !x.balances.is_empty() {
            for r in &x.balances {
                let w = Wallet::new(r.platform, &r.user_id);
                if book.balance(&w) != r.balance {
                    return Err(invalid(format!(
                        "`{}` on {}: the balance is {} but its entries add up to {}",
                        r.user_id,
                        r.platform.as_str(),
                        r.balance,
                        book.balance(&w)
                    )));
                }
            }
        }
        let tmp = self.path.with_extension("import.tmp");
        let mut f = File::create(&tmp).map_err(io(&tmp))?;
        f.write_all(&buf).map_err(io(&tmp))?;
        f.sync_all().map_err(io(&tmp))?;
        drop(f);
        let backup = if self.path.exists() {
            let b = self
                .path
                .with_extension(format!("before-import-{now_ms}.jsonl"));
            std::fs::rename(&self.path, &b).map_err(io(&self.path))?;
            Some(b)
        } else {
            None
        };
        std::fs::rename(&tmp, &self.path).map_err(io(&self.path))?;
        self.file = None;
        let entries = book.entries.len();
        let wallets = book.balances.len();
        self.book = book;
        Ok(Imported {
            mode: "replace",
            wallets,
            entries,
            backup,
        })
    }
}

fn replay_bytes(bytes: &[u8]) -> (Book, Replay) {
    let mut book = Book::new();
    let mut replay = Replay::default();
    for raw in bytes.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
        match serde_json::from_slice::<Line>(raw) {
            Ok(l) => book.line(l),
            Err(_) => replay.skipped_lines += 1,
        }
    }
    replay.entries = book.entries.len();
    replay.wallets = book.balances.len();
    (book, replay)
}

/// A points command in chat.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Command {
    /// `!points`, or `!points <name>`.
    Points(Option<String>),
    /// `!give <name> <n>`; `None` when `n` isn't a number.
    Give(String, Option<i64>),
    /// `!addpoints <name> <n>`, moderators only; `n` may be negative.
    Add(String, Option<i64>),
    /// `!setpoints <name> <n>`, moderators only.
    Set(String, Option<i64>),
    /// `!link` (a new code), `!link <code>` (from the other platform), `!link confirm`.
    Link(Option<String>),
    /// `!unlink`, or a moderator's `!unlink <name>`.
    Unlink(Option<String>),
}

impl Command {
    fn parse(text: &str) -> Option<Self> {
        let mut words = text.split_whitespace();
        let cmd = words.next()?.strip_prefix('!')?.to_lowercase();
        let name = words.next().map(str::to_owned);
        let n = words.next().map(|s| s.replace(',', "").parse::<i64>().ok());
        let two = |f: fn(String, Option<i64>) -> Command| Some(f(name.clone()?, n?));
        match cmd.as_str() {
            "points" => Some(Command::Points(name.clone())),
            "give" => two(Command::Give).or_else(|| Some(Command::Give(String::new(), None))),
            "addpoints" => two(Command::Add).or_else(|| Some(Command::Add(String::new(), None))),
            "setpoints" => two(Command::Set).or_else(|| Some(Command::Set(String::new(), None))),
            "link" => Some(Command::Link(name.clone())),
            "unlink" => Some(Command::Unlink(name.clone())),
            _ => None,
        }
    }
}

/// `!link confirm` (or `yes`).
fn is_confirm(word: &str) -> bool {
    word.eq_ignore_ascii_case("confirm") || word.eq_ignore_ascii_case("yes")
}

fn other_platform(p: Platform) -> Platform {
    match p {
        Platform::Twitch => Platform::Youtube,
        Platform::Youtube => Platform::Twitch,
    }
}

/// A platform's name the way chat writes it.
fn label(p: Platform) -> &'static str {
    match p {
        Platform::Twitch => "Twitch",
        Platform::Youtube => "YouTube",
    }
}

/// The letters a link code uses: no 0/O, 1/I/L, so it reads back off a stream without doubt.
const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
/// How long a link code is.
pub const CODE_LEN: usize = 6;

/// A fresh link code, from the OS's randomness: anyone in chat sees it, so it mustn't be
/// guessable before it's shown.
fn new_code() -> String {
    let mut buf = [0u8; CODE_LEN];
    getrandom::fill(&mut buf).expect("the OS has randomness");
    buf.iter()
        .map(|b| CODE_ALPHABET[*b as usize % CODE_ALPHABET.len()] as char)
        .collect()
}

fn at(name: &str) -> String {
    format!("@{}", name.trim_start_matches('@'))
}

/// `1234567` as `1,234,567`.
pub fn grouped(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// The ledger's place in the engine's state folder.
pub fn ledger_path(state_dir: &Path) -> PathBuf {
    state_dir.join("points").join("ledger.jsonl")
}

#[cfg(test)]
mod tests;
