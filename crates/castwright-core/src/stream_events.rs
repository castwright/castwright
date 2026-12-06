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

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// What the leaderboard shows for an anonymous gifter.
pub const ANONYMOUS: &str = "Anonymous";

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
    fn key(&self) -> Option<String> {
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
    /// A fake event from `stream-events.test`: shown, never counted.
    #[serde(default, skip_serializing_if = "is_false")]
    pub test: bool,
    /// Ticked off the hit list.
    #[serde(default, skip_serializing_if = "is_false")]
    pub ack: bool,
}

impl StreamEvent {
    /// How many subs or memberships a gift event gave (1 if the amount is missing).
    fn gift_count(&self) -> u64 {
        match &self.amount {
            Some(Amount::Subs { count, .. }) => u64::from(*count),
            _ => 1,
        }
    }
}

fn is_false(b: &bool) -> bool {
    !*b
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
    fn add(&mut self, e: &StreamEvent) {
        *self.counts.entry(e.kind).or_default() += 1;
        if let Some(cents) = e.usd_cents {
            self.usd_cents += cents;
        }
        match &e.amount {
            Some(Amount::Bits { bits }) => self.bits += bits,
            Some(Amount::Money { micros, currency }) => {
                *self.money.entry(currency.to_uppercase()).or_default() += micros;
            }
            Some(Amount::Viewers { viewers }) if e.kind == Kind::Raid => self.raids.push(Raid {
                platform: e.platform,
                from: e.user.shown().to_owned(),
                viewers: *viewers,
            }),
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

    /// Adds an event; false (and nothing changes) if it's a redelivery.
    fn apply(&mut self, e: StreamEvent) -> bool {
        if self.is_duplicate(&e) {
            return false;
        }
        if let Some(pid) = &e.platform_id {
            self.seen.insert((e.platform, pid.clone()));
        }
        if !e.test {
            self.totals.add(&e);
            if e.kind.is_gift() {
                self.add_gift(&e);
            }
        }
        self.events.push(e);
        true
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
        for e in s.events.iter().filter(|e| !e.test && e.kind.is_gift()) {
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
    /// Already recorded this session (same platform and platform id): nothing changed.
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
    Open { at_ms: u64 },
    Event(Box<StreamEvent>),
    Ack { id: u64, ack: bool },
    Close { at_ms: u64 },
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
                Ok(Line::Close { .. }) => session.closed = true,
                Err(_) => self.replay.skipped_lines += 1,
            }
        }
        session
    }

    /// What the last [`Store::open`] found on disk.
    pub fn replay(&self) -> &Replay {
        &self.replay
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
        Ok(Some(open.session.id))
    }

    /// Records an event in the open session and gives it an engine id. Outside a session only
    /// test events are taken (for designing overlays off air); they get an id but aren't kept.
    pub fn record(&mut self, mut e: StreamEvent) -> Result<Recorded> {
        e.ack = false;
        let Some(open) = self.current.as_mut() else {
            if e.test {
                e.id = self.next_id;
                self.next_id += 1;
                return Ok(Recorded::New(Box::new(e)));
            }
            return Err(StreamEventError::NotLive);
        };
        if open.session.is_duplicate(&e) {
            return Ok(Recorded::Duplicate);
        }
        e.id = self.next_id;
        append(
            &mut open.file,
            &open.path,
            &Line::Event(Box::new(e.clone())),
        )?;
        self.next_id += 1;
        open.session.apply(e.clone());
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

    /// Gifters across every session, this one included, most gifts first. Twitch gifters
    /// start from Twitch's own all-time count; YouTube from when Castwright started counting.
    /// Anonymous gifts aren't on it: they're nobody's.
    pub fn all_time(&self) -> Vec<Gifter> {
        self.all_time.board(self.session())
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
            test: false,
            ack: false,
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
}
