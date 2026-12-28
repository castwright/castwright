// SPDX-License-Identifier: AGPL-3.0-or-later
//! Post-stream recap and VOD chapters (#688): one place that sums up a stream, built on the
//! stream events ([`crate::stream_events`], #214) and the credits' rules ([`crate::credits`],
//! #226).
//!
//! No network code here. The API keeps a [`Timeline`] per stream (go-live, program scene
//! changes, the YouTube video, the end), works a [`Recap`] out of it and the stream's
//! [`Session`], and saves it in `<stream events dir>/recaps/<session id>.json` when the
//! stream ends, so old recaps can be looked up. Posting is the API's and the engine's job;
//! this module only builds the text and checks it.
//!
//! **What's in a recap**, from what the engine records, and nothing invented:
//! - New followers, new subs and members (resubs and milestones too; gifted ones aren't: the
//!   gifter is credited), new Patreon patrons, gifters (the stream's leaderboard), raiders,
//!   bits, and tips by platform: Super Chats and Stickers, donations and charity, money per
//!   currency with no conversion.
//! - Goals: each goal as it stood when the stream ended, and whether it reached its target.
//! - Names follow the credits' rules: test events, refunds, hidden events (a moderator's
//!   removal, #259) and gift recipients never earn a name. Amounts follow the totals: a
//!   removed user's money stays counted, because it was real.
//! - Top chatters: the [`Rules::top_chatters`] who sent the most messages, from the stream's
//!   chatter counts ([`crate::chatters`]: who and how many, never what they said). The
//!   broadcaster and anyone [`Rules::ignore_chatters`] names (bots) are left out.
//!
//! **Chapters** ([`build_chapters`]) come from program scene changes, stream markers and (on
//! DJ streams, later) the tracklist, with YouTube's rules applied so the description is
//! accepted as chapters: the first at `0:00`, at least [`MIN_CHAPTERS`], each at least
//! [`YOUTUBE_MIN_SECS`] long. A scene chapter must also last [`Rules::min_scene_secs`];
//! anything shorter is a hop and folds into its neighbour (see [`build_chapters`]). Markers
//! and tracks outrank scenes: when one of them and a scene change are too close, the scene
//! change goes.
//!
//! **A stop that keeps the broadcast** leaves a gap each platform's VOD treats its own way:
//! [`split`] gives each VOD its own chapter list from `0:00` (see the `vods` module for what
//! is measured and what is assumed). The recap's `chapters` are the first YouTube VOD's.
//!
//! **Drafts.** Every recap has three: the chapter lines for the YouTube VOD description, and
//! copy-ready text for Twitch chat and for Discord. Any of them can be edited; an edit sticks
//! until it's cleared. **Nothing posts by itself**: the only thing that writes anywhere is
//! the API's explicit post, and it writes the YouTube chapters inside a marked block
//! ([`set_block`]) so the rest of the description is never touched.

use std::collections::{BTreeMap, HashSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::chatters::{Chatters, TopChatter};
use crate::credits::Name;
use crate::goals::{GoalView, Preset, Window};
use crate::stream_events::{Amount, Gifter, Kind, Platform, Raid, Session, StreamEvent};

mod vods;
pub use vods::{
    Basis, DEFAULT_TWITCH_NEW_VOD_SECS, Gap, Vod, VodGap, VodInputs, VodPosition, VodRules, split,
};

/// YouTube's shortest chapter.
pub const YOUTUBE_MIN_SECS: u64 = 10;
/// YouTube shows chapters only when there are at least this many.
pub const MIN_CHAPTERS: usize = 3;
/// How long a scene must stay on program to be a chapter, unless the config says otherwise.
pub const DEFAULT_SCENE_SECS: u64 = 60;
/// The longest chapter title kept; longer ones are cut.
pub const MAX_TITLE: usize = 100;
/// YouTube's limit on a description, in bytes.
pub const MAX_DESCRIPTION: usize = 5000;
/// Twitch's limit on one chat message.
pub const TWITCH_MAX: usize = 500;
/// Discord's limit on one message.
pub const DISCORD_MAX: usize = 2000;
/// The first line of the chapters block in a YouTube description.
pub const BLOCK_START: &str = "--- Chapters ---";
/// The last line of the chapters block.
pub const BLOCK_END: &str = "--- End of chapters ---";
/// What a recap would hold but the engine doesn't record, so it's left out.
/// Empty since top chatters are counted (#688); kept so the recap's shape doesn't change.
pub const NOT_RECORDED: &[&str] = &[];
/// How many top chatters a recap names, unless the config says otherwise.
pub const DEFAULT_TOP_CHATTERS: usize = 10;
/// The longest `[recap] keep_chatters_days` may be: ten years.
pub const MAX_KEEP_DAYS: u64 = 3650;
/// The most top chatters a recap may name.
pub const MAX_TOP_CHATTERS: usize = 50;

// ---------- summary ----------

/// People who did one thing, once each, in the order they first did it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct People {
    /// Events, not people: a sub and a resub from one person count twice.
    pub count: u64,
    pub names: Vec<Name>,
}

/// Bits this stream (Twitch only).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cheers {
    pub bits: u64,
    pub names: Vec<Name>,
}

/// One platform's tips: Super Chats and Stickers, donations and charity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tips {
    pub platform: Platform,
    pub count: u64,
    /// Micros per currency (upper-case ISO code), as the totals count them.
    pub money: BTreeMap<String, u64>,
    pub names: Vec<Name>,
}

/// A goal as it stood when the stream ended (or now, while live).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalResult {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub preset: Preset,
    pub window: Window,
    /// `points`, `usd_cents`, `follows` or `gifts`.
    pub unit: String,
    pub target: u64,
    pub progress: u64,
    pub reached: bool,
}

impl GoalResult {
    /// From the goals' own view.
    pub fn of(v: &GoalView) -> Self {
        Self {
            id: v.spec.id.clone().unwrap_or_default(),
            label: v.spec.label.clone(),
            preset: v.spec.preset,
            window: v.spec.window,
            unit: v.unit.to_owned(),
            target: v.spec.target,
            progress: v.progress,
            reached: v.spec.target > 0 && v.progress >= v.spec.target,
        }
    }

    fn name(&self) -> String {
        match &self.label {
            Some(l) if !l.trim().is_empty() => l.trim().to_owned(),
            _ => self.preset.label().to_owned(),
        }
    }
}

/// What happened this stream, from its events.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub followers: People,
    /// Subs, resubs, members and milestones; never a gifted one.
    pub subs: People,
    /// New Patreon pledges (#434).
    pub patrons: People,
    /// This stream's gifters, most gifts first.
    pub gifters: Vec<Gifter>,
    pub raiders: Vec<Raid>,
    pub cheers: Cheers,
    /// Per platform, Twitch then YouTube then the rest.
    pub tips: Vec<Tips>,
    pub goals: Vec<GoalResult>,
    /// Who sent the most chat messages, most first ([`Rules::top_chatters`] of them).
    #[serde(default)]
    pub top_chatters: Vec<TopChatter>,
}

/// Whether an event earns a name (the credits' rule).
fn named(e: &StreamEvent) -> bool {
    !e.test && !e.hidden && !e.gifted && !e.refund
}

/// Whether an event counts toward the amounts (the totals' rule).
fn counted(e: &StreamEvent) -> bool {
    !e.test && !e.gifted && !e.refund
}

fn is_patreon(e: &StreamEvent) -> bool {
    e.platform == Platform::External
        && e.kind == Kind::Member
        && e.platform_id
            .as_deref()
            .is_some_and(|p| p.starts_with("patreon:"))
}

/// Names once per person per platform; anonymous once per platform. The latest name wins.
#[derive(Default)]
struct NameList {
    names: Vec<Name>,
    seen: BTreeMap<(Platform, String), usize>,
}

impl NameList {
    fn add(&mut self, e: &StreamEvent) {
        let key = match e.user.key() {
            Some(k) => k,
            None => "\u{0}anonymous".to_owned(),
        };
        let name = Name {
            platform: e.platform,
            display: e.user.shown().to_owned(),
            anonymous: e.user.key().is_none(),
        };
        match self.seen.get(&(e.platform, key.clone())) {
            Some(&i) => self.names[i] = name,
            None => {
                self.seen.insert((e.platform, key), self.names.len());
                self.names.push(name);
            }
        }
    }
}

impl Summary {
    /// The stream's summary from its session. Goals aren't in a session: add them with
    /// [`Summary::with_goals`].
    pub fn of(session: &Session) -> Self {
        let mut followers = (0, NameList::default());
        let mut subs = (0, NameList::default());
        let mut patrons = (0, NameList::default());
        let mut cheers = NameList::default();
        let mut tips: BTreeMap<Platform, (Tips, NameList)> = BTreeMap::new();
        for e in &session.events {
            if !counted(e) {
                continue;
            }
            let list = match e.kind {
                Kind::Follow => Some(&mut followers),
                Kind::Member if is_patreon(e) => Some(&mut patrons),
                Kind::Sub | Kind::Resub | Kind::Member | Kind::MemberMilestone => Some(&mut subs),
                _ => None,
            };
            if let Some((count, names)) = list {
                *count += 1;
                if named(e) {
                    names.add(e);
                }
                continue;
            }
            match e.kind {
                Kind::Cheer if named(e) => cheers.add(e),
                Kind::SuperChat | Kind::SuperSticker | Kind::Donation | Kind::Charity => {
                    let (t, names) = tips.entry(e.platform).or_insert_with(|| {
                        (
                            Tips {
                                platform: e.platform,
                                count: 0,
                                money: BTreeMap::new(),
                                names: Vec::new(),
                            },
                            NameList::default(),
                        )
                    });
                    t.count += 1;
                    if let Some(Amount::Money { micros, currency }) = &e.amount {
                        *t.money.entry(currency.to_uppercase()).or_default() += micros;
                    }
                    if named(e) {
                        names.add(e);
                    }
                }
                _ => {}
            }
        }
        let people = |(count, names): (u64, NameList)| People {
            count,
            names: names.names,
        };
        Self {
            followers: people(followers),
            subs: people(subs),
            patrons: people(patrons),
            gifters: session.leaderboard(),
            raiders: session.totals.raids.clone(),
            cheers: Cheers {
                bits: session.totals.bits,
                names: cheers.names,
            },
            tips: tips
                .into_values()
                .map(|(mut t, names)| {
                    t.names = names.names;
                    t
                })
                .collect(),
            goals: Vec::new(),
            top_chatters: Vec::new(),
        }
    }

    pub fn with_goals(mut self, goals: Vec<GoalResult>) -> Self {
        self.goals = goals;
        self
    }

    /// The top chatters from the stream's chatter counts, by `rules`.
    pub fn with_chatters(mut self, chatters: Option<&Chatters>, rules: &Rules) -> Self {
        self.top_chatters = chatters
            .map(|c| c.top(rules.top_chatters, &rules.ignore_chatters))
            .unwrap_or_default();
        self
    }
}

// ---------- chapters ----------

/// Where a chapter came from. Later variants outrank earlier ones when two are too close.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// A program scene change.
    Scene,
    /// A stream marker (#687).
    Marker,
    /// A track from a DJ set's tracklist (#685).
    Track,
}

/// Something that may start a chapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Point {
    /// Milliseconds since the Unix epoch.
    pub at_ms: u64,
    pub title: String,
    pub source: Source,
}

/// One chapter: where it starts in the VOD, and its title.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chapter {
    pub at_secs: u64,
    pub title: String,
    pub source: Source,
}

/// How chapters are picked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rules {
    /// How long a scene must stay on program to be a chapter (never under
    /// [`YOUTUBE_MIN_SECS`]).
    pub min_scene_secs: u64,
    /// Whether the auto switcher's scene changes make chapters. Off by default: it flips
    /// cameras as the scope arm moves, which is camera work, not a new part of the show.
    pub auto_switches: bool,
    /// How many top chatters to name; 0 names none.
    pub top_chatters: usize,
    /// Chatters never named as top chatters (bots): logins, display names or user ids,
    /// ignoring case. [`crate::chatters::DEFAULT_IGNORE`] unless the config sets its own.
    pub ignore_chatters: Vec<String>,
    /// Whether chatters are counted at all (#793). Off, nothing about who chatted is kept or
    /// written, no top chatters are named, and points can't pick up who chatted lately after
    /// an engine restart.
    pub count_chatters: bool,
    /// Days to keep a past stream's chatter counts, from when it started; 0 keeps them.
    pub keep_chatters_days: u64,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            min_scene_secs: DEFAULT_SCENE_SECS,
            auto_switches: false,
            top_chatters: DEFAULT_TOP_CHATTERS,
            ignore_chatters: crate::chatters::default_ignore(),
            count_chatters: true,
            keep_chatters_days: 0,
        }
    }
}

impl Rules {
    /// From the config's `[recap]` table: `min_chapter_secs`, `auto_switch_chapters`,
    /// `top_chatters`, `ignore_chatters`, `count_chatters`, `keep_chatters_days`. Bad values
    /// keep the default and are reported, except a bad `count_chatters`: that turns counting
    /// off, since whoever wrote it was most likely trying to.
    pub fn from_config(extra: &toml::Table) -> (Self, Vec<String>) {
        let mut r = Self::default();
        let mut problems = Vec::new();
        let Some(t) = extra.get("recap") else {
            return (r, problems);
        };
        let Some(t) = t.as_table() else {
            problems.push("[recap] isn't a table".into());
            return (r, problems);
        };
        match t.get("min_chapter_secs") {
            None => {}
            Some(toml::Value::Integer(n)) if *n >= YOUTUBE_MIN_SECS as i64 => {
                r.min_scene_secs = *n as u64
            }
            Some(v) => problems.push(format!(
                "[recap] min_chapter_secs = {v}: must be a whole number of seconds, at least {YOUTUBE_MIN_SECS}"
            )),
        }
        match t.get("auto_switch_chapters") {
            None => {}
            Some(toml::Value::Boolean(b)) => r.auto_switches = *b,
            Some(v) => problems.push(format!(
                "[recap] auto_switch_chapters = {v}: must be true or false"
            )),
        }
        match t.get("top_chatters") {
            None => {}
            Some(toml::Value::Integer(n)) if (0..=MAX_TOP_CHATTERS as i64).contains(n) => {
                r.top_chatters = *n as usize
            }
            Some(v) => problems.push(format!(
                "[recap] top_chatters = {v}: must be a whole number from 0 to {MAX_TOP_CHATTERS}"
            )),
        }
        match t.get("ignore_chatters") {
            None => {}
            Some(toml::Value::Array(a)) if a.iter().all(|v| v.is_str()) => {
                r.ignore_chatters = a
                    .iter()
                    .filter_map(|v| v.as_str())
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect()
            }
            Some(v) => problems.push(format!(
                "[recap] ignore_chatters = {v}: must be a list of names"
            )),
        }
        match t.get("count_chatters") {
            None => {}
            Some(toml::Value::Boolean(b)) => r.count_chatters = *b,
            Some(v) => {
                r.count_chatters = false;
                problems.push(format!(
                    "[recap] count_chatters = {v}: must be true or false; chatters aren't counted until it is"
                ));
            }
        }
        match t.get("keep_chatters_days") {
            None => {}
            Some(toml::Value::Integer(n)) if (0..=MAX_KEEP_DAYS as i64).contains(n) => {
                r.keep_chatters_days = *n as u64
            }
            Some(v) => problems.push(format!(
                "[recap] keep_chatters_days = {v}: must be a whole number of days from 0 (keep them) to {MAX_KEEP_DAYS}"
            )),
        }
        (r, problems)
    }
}

/// Chapters, and why some were left out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Built {
    pub chapters: Vec<Chapter>,
    pub notes: Vec<String>,
    /// YouTube would take these as chapters.
    pub youtube_ok: bool,
}

/// A title YouTube takes: one line, no angle brackets (YouTube refuses a description with
/// them), spaces collapsed, at most [`MAX_TITLE`] characters.
pub fn clean_title(s: &str) -> String {
    let words: Vec<&str> = s
        .split(|c: char| c.is_whitespace() || c == '<' || c == '>')
        .filter(|w| !w.is_empty())
        .collect();
    words.join(" ").chars().take(MAX_TITLE).collect()
}

fn source_name(s: Source) -> &'static str {
    match s {
        Source::Scene => "scene",
        Source::Marker => "marker",
        Source::Track => "track",
    }
}

/// Chapters for a VOD that starts at `start_ms` and ends at `end_ms`, from `points`.
///
/// 1. Points are put in time order, as seconds into the VOD. Two at the same second keep the
///    higher-ranked one ([`Source`]). A point before the start counts as at `0:00`.
/// 2. If nothing starts at `0:00`, a `Start` scene chapter does.
/// 3. Neighbours with the same title are one chapter.
/// 4. While a chapter is too short (a scene under [`Rules::min_scene_secs`], anything under
///    [`YOUTUBE_MIN_SECS`]), the shortest one is folded away: a scene into the chapter
///    before it (the hop was part of it), or a marker or track into itself, taking the
///    lower-ranked chapter that follows. Two markers too close keep the first. A short last
///    chapter (the stream ended just after) folds into the one before. When the first
///    chapter goes, the next one starts at `0:00`. Then step 3 again.
/// 5. Fewer than [`MIN_CHAPTERS`] left: the chapters are kept for the recap, but YouTube
///    wouldn't show them, so `youtube_ok` is false and a note says why.
///
/// A marker or track that had to go is named in `notes`; a scene hop isn't.
pub fn build_chapters(start_ms: u64, end_ms: u64, points: Vec<Point>, rules: &Rules) -> Built {
    let total = end_ms.saturating_sub(start_ms) / 1000;
    let mut notes = Vec::new();
    let mut pts: Vec<Chapter> = points
        .into_iter()
        .filter(|p| p.at_ms <= end_ms)
        .map(|p| Chapter {
            at_secs: p.at_ms.saturating_sub(start_ms) / 1000,
            title: clean_title(&p.title),
            source: p.source,
        })
        .filter(|c| !c.title.is_empty())
        .collect();
    pts.sort_by(|a, b| a.at_secs.cmp(&b.at_secs).then(b.source.cmp(&a.source)));
    pts.dedup_by(|later, kept| later.at_secs == kept.at_secs);
    if pts.is_empty() {
        notes.push("no scene changes or markers were recorded for this stream".into());
        return Built {
            chapters: pts,
            notes,
            youtube_ok: false,
        };
    }
    if pts[0].at_secs > 0 {
        pts.insert(
            0,
            Chapter {
                at_secs: 0,
                title: "Start".into(),
                source: Source::Scene,
            },
        );
    }
    coalesce(&mut pts);
    let min = |c: &Chapter| match c.source {
        Source::Scene => rules.min_scene_secs.max(YOUTUBE_MIN_SECS),
        _ => YOUTUBE_MIN_SECS,
    };
    while pts.len() > 1 {
        let len = |i: usize, pts: &[Chapter]| {
            pts.get(i + 1)
                .map_or(total, |n| n.at_secs)
                .saturating_sub(pts[i].at_secs)
        };
        let Some(i) = (0..pts.len())
            .filter(|&i| len(i, &pts) < min(&pts[i]))
            .min_by_key(|&i| (len(i, &pts), i))
        else {
            break;
        };
        let last = i + 1 == pts.len();
        let drop = if !last && pts[i].source > Source::Scene && pts[i].source >= pts[i + 1].source {
            i + 1
        } else {
            i
        };
        let gone = pts.remove(drop);
        if gone.source != Source::Scene {
            notes.push(format!(
                "left out {} `{}` at {}: too close to the next chapter or the end (YouTube needs {YOUTUBE_MIN_SECS} s)",
                source_name(gone.source),
                gone.title,
                timestamp(gone.at_secs),
            ));
        }
        if drop == 0 {
            pts[0].at_secs = 0;
        }
        coalesce(&mut pts);
    }
    let long_enough = pts.len() > 1 || total >= YOUTUBE_MIN_SECS;
    let youtube_ok = pts.len() >= MIN_CHAPTERS && long_enough;
    if !youtube_ok {
        notes.push(format!(
            "YouTube needs at least {MIN_CHAPTERS} chapters of {YOUTUBE_MIN_SECS} s or more; this stream has {}",
            pts.len()
        ));
    }
    Built {
        chapters: pts,
        notes,
        youtube_ok,
    }
}

/// Neighbours with the same title become one: the earlier stays.
fn coalesce(pts: &mut Vec<Chapter>) {
    pts.dedup_by(|later, kept| later.title == kept.title);
}

/// `0:00`, `4:05`, `1:02:03`.
pub fn timestamp(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// `0:00`, `04:05`, `1:02:03` back to seconds.
fn parse_timestamp(s: &str) -> Option<u64> {
    let parts: Vec<&str> = s.split(':').collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    let mut total = 0u64;
    for (i, p) in parts.iter().enumerate() {
        if p.is_empty() || p.len() > 2 || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let n: u64 = p.parse().ok()?;
        // Minutes and seconds after the first part stay under 60.
        if i > 0 && n >= 60 {
            return None;
        }
        total = total * 60 + n;
    }
    Some(total)
}

/// The chapter lines for a description: `0:00 Bench`, one per line.
pub fn chapter_text(chapters: &[Chapter]) -> String {
    chapters
        .iter()
        .map(|c| format!("{} {}", timestamp(c.at_secs), c.title))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Checks chapter lines (a draft, maybe edited) against YouTube's rules and reads them: every
/// non-blank line a timestamp and a title, the first at `0:00`, each at least
/// [`YOUTUBE_MIN_SECS`] after the one before, at least [`MIN_CHAPTERS`], and no angle
/// brackets. Says what's wrong.
pub fn parse_chapters(text: &str) -> Result<Vec<(u64, String)>, String> {
    let mut out: Vec<(u64, String)> = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if line.contains(['<', '>']) {
            return Err(format!(
                "line {}: YouTube doesn't take < or > in a description",
                n + 1
            ));
        }
        let (stamp, title) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let Some(at) = parse_timestamp(stamp) else {
            return Err(format!(
                "line {}: `{line}` doesn't start with a time like 0:00 or 1:02:03",
                n + 1
            ));
        };
        let title = title.trim();
        if title.is_empty() {
            return Err(format!(
                "line {}: the chapter at {stamp} has no title",
                n + 1
            ));
        }
        match out.last() {
            None if at != 0 => return Err("the first chapter must be at 0:00".into()),
            Some((prev, _)) if at < prev + YOUTUBE_MIN_SECS => {
                return Err(format!(
                    "line {}: {stamp} is less than {YOUTUBE_MIN_SECS} s after the chapter before",
                    n + 1
                ));
            }
            _ => {}
        }
        out.push((at, title.to_owned()));
    }
    if out.len() < MIN_CHAPTERS {
        return Err(format!(
            "YouTube needs at least {MIN_CHAPTERS} chapters; there's {}",
            out.len()
        ));
    }
    Ok(out)
}

/// Where the chapters block is in `desc`: from the start of its first line to the end of its
/// last. `Err` when there's a start line with no end after it: changing that would mean
/// guessing where the block stops.
fn find_block(desc: &str) -> Result<Option<(usize, usize)>, String> {
    let at_line_start = |i: usize| i == 0 || desc.as_bytes()[i - 1] == b'\n';
    let Some(start) = desc
        .match_indices(BLOCK_START)
        .map(|(i, _)| i)
        .find(|&i| at_line_start(i))
    else {
        return Ok(None);
    };
    let rest = start + BLOCK_START.len();
    let end = desc[rest..]
        .match_indices(BLOCK_END)
        .map(|(i, _)| rest + i)
        .find(|&i| at_line_start(i))
        .ok_or_else(|| {
            format!(
                "the description has a `{BLOCK_START}` line but no `{BLOCK_END}` after it: fix it in YouTube Studio first"
            )
        })?;
    Ok(Some((start, end + BLOCK_END.len())))
}

/// `desc` with its chapters block set to `chapters` (`None`: taken out). An existing block is
/// replaced where it is; with none, the block goes at the end after a blank line. Nothing
/// outside the block changes, except the blank lines either side of a block taken out.
/// Refused when the result is over [`MAX_DESCRIPTION`] bytes.
pub fn set_block(desc: &str, chapters: Option<&str>) -> Result<String, String> {
    let block = chapters.map(|c| format!("{BLOCK_START}\n{}\n{BLOCK_END}", c.trim()));
    let out = match (find_block(desc)?, block) {
        (Some((s, e)), Some(b)) => format!("{}{b}{}", &desc[..s], &desc[e..]),
        (Some((s, e)), None) => {
            let (before, after) = (desc[..s].trim_end(), desc[e..].trim_start());
            match (before.is_empty(), after.is_empty()) {
                (false, false) => format!("{before}\n\n{after}"),
                _ => format!("{before}{after}"),
            }
        }
        (None, Some(b)) => {
            let before = desc.trim_end();
            if before.is_empty() {
                b
            } else {
                format!("{before}\n\n{b}")
            }
        }
        (None, None) => desc.to_owned(),
    };
    if out.len() > MAX_DESCRIPTION {
        return Err(format!(
            "the description would be {} bytes with the chapters; YouTube takes {MAX_DESCRIPTION}",
            out.len()
        ));
    }
    Ok(out)
}

// ---------- the timeline ----------

/// One line of a stream's timeline file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
pub enum Mark {
    /// Went live, with the scene on program then. Again after a stop that kept the broadcast.
    Live {
        at_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scene: Option<String>,
    },
    /// Program switched scenes. `auto`: the auto switcher or a switch rule did it.
    Scene {
        at_ms: u64,
        scene: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        auto: bool,
    },
    /// Stopped, broadcast kept.
    Off { at_ms: u64 },
    /// The YouTube video (the broadcast's id) this stream went to.
    Video { at_ms: u64, id: String },
    /// Ended.
    End { at_ms: u64 },
}

/// A stream's timeline, read back from its file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Timeline {
    pub marks: Vec<Mark>,
}

impl Timeline {
    /// When the VOD starts: the first go-live.
    pub fn started_ms(&self) -> Option<u64> {
        self.marks.iter().find_map(|m| match m {
            Mark::Live { at_ms, .. } => Some(*at_ms),
            _ => None,
        })
    }

    pub fn ended_ms(&self) -> Option<u64> {
        self.marks.iter().rev().find_map(|m| match m {
            Mark::End { at_ms } => Some(*at_ms),
            _ => None,
        })
    }

    /// Each YouTube video once, in the order first seen.
    pub fn videos(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        self.marks
            .iter()
            .filter_map(|m| match m {
                Mark::Video { id, .. } if seen.insert(id.clone()) => Some(id.clone()),
                _ => None,
            })
            .collect()
    }

    /// The YouTube videos recorded since the last go-live: a go-live records each of its
    /// videos once, even one an earlier go-live went to, so the recap can tell a reused
    /// broadcast from a new one.
    pub fn videos_since_live(&self) -> Vec<String> {
        let from = self
            .marks
            .iter()
            .rposition(|m| matches!(m, Mark::Live { .. }))
            .unwrap_or(0);
        let mut seen = HashSet::new();
        self.marks[from..]
            .iter()
            .filter_map(|m| match m {
                Mark::Video { id, .. } if seen.insert(id.clone()) => Some(id.clone()),
                _ => None,
            })
            .collect()
    }

    /// The scene changes as chapter points, titled by `names` (scene id → name; the id when
    /// it has none). The auto switcher's are left out unless `rules` takes them.
    pub fn scene_points(&self, names: &BTreeMap<String, String>, rules: &Rules) -> Vec<Point> {
        let title = |id: &str| {
            names
                .get(id)
                .filter(|n| !n.trim().is_empty())
                .cloned()
                .unwrap_or_else(|| id.to_owned())
        };
        self.marks
            .iter()
            .filter_map(|m| match m {
                Mark::Live {
                    at_ms,
                    scene: Some(s),
                } => Some((*at_ms, s)),
                Mark::Scene { at_ms, scene, auto } if !auto || rules.auto_switches => {
                    Some((*at_ms, scene))
                }
                _ => None,
            })
            .map(|(at_ms, s)| Point {
                at_ms,
                title: title(s),
                source: Source::Scene,
            })
            .collect()
    }

    fn parse(bytes: &[u8]) -> Self {
        let marks = bytes
            .split(|&b| b == b'\n')
            .filter(|l| !l.is_empty())
            // A line torn by a crash is skipped, like the stream events'.
            .filter_map(|l| serde_json::from_slice(l).ok())
            .collect();
        Self { marks }
    }
}

// ---------- the recap ----------

/// Draft text, one per place it goes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Drafts {
    /// The chapter lines for the YouTube VOD description (empty when YouTube wouldn't take
    /// them as chapters).
    pub youtube: String,
    /// One chat message, at most [`TWITCH_MAX`] characters.
    pub twitch: String,
    /// One Discord message (Markdown), at most [`DISCORD_MAX`] characters.
    pub discord: String,
}

/// Edits to the drafts; `None` keeps the generated text.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Edits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub youtube: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub twitch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discord: Option<String>,
}

impl Edits {
    fn apply(&self, d: Drafts) -> Drafts {
        Drafts {
            youtube: self.youtube.clone().unwrap_or(d.youtube),
            twitch: self.twitch.clone().unwrap_or(d.twitch),
            discord: self.discord.clone().unwrap_or(d.discord),
        }
    }

    /// Which drafts are edited.
    pub fn names(&self) -> Vec<&'static str> {
        [
            ("youtube", self.youtube.is_some()),
            ("twitch", self.twitch.is_some()),
            ("discord", self.discord.is_some()),
        ]
        .into_iter()
        .filter_map(|(n, on)| on.then_some(n))
        .collect()
    }
}

/// One time the chapters were written to a YouTube video.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Posted {
    pub at_ms: u64,
    pub video_id: String,
    /// False when the description already had exactly these chapters: nothing was written.
    pub changed: bool,
}

/// One stream's recap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recap {
    /// The stream events session's id (when it opened, in ms since the Unix epoch).
    pub session: u64,
    /// Still on air (or stopped with the broadcast kept): it may change.
    pub live: bool,
    /// The first go-live, where the VOD's `0:00` is.
    pub started_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_ms: Option<u64>,
    pub duration_secs: u64,
    pub summary: Summary,
    /// What a recap would show but the engine doesn't record ([`NOT_RECORDED`]).
    pub not_recorded: Vec<String>,
    pub chapters: Vec<Chapter>,
    /// Why chapters were left out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chapter_notes: Vec<String>,
    /// YouTube would take the generated chapters.
    pub youtube_ok: bool,
    /// The YouTube videos (broadcast ids) this stream went to.
    #[serde(default)]
    pub youtube_videos: Vec<String>,
    /// What to post: the generated text, or the edit where there is one.
    pub drafts: Drafts,
    /// The edits kept over the generated text.
    #[serde(default)]
    pub edits: Edits,
    /// Every post of the chapters, oldest first.
    #[serde(default)]
    pub posted: Vec<Posted>,
    /// Each platform's VODs with their own chapters from `0:00` ([`split`]): one per platform
    /// unless a stop that kept the broadcast made the platform start a new one. `chapters`,
    /// `youtube_ok` and the `youtube` draft are YouTube's first.
    #[serde(default)]
    pub vods: Vec<Vod>,
}

/// What a recap is worked out from.
pub struct Inputs<'a> {
    pub session: &'a Session,
    pub timeline: &'a Timeline,
    pub goals: Vec<GoalResult>,
    /// Stream markers (#687), as chapter points.
    pub markers: Vec<Point>,
    /// A DJ set's tracklist (#685), as chapter points.
    pub tracks: Vec<Point>,
    /// The stream's chatter counts, if any were kept.
    pub chatters: Option<&'a Chatters>,
    /// Scene id → name.
    pub scene_names: &'a BTreeMap<String, String>,
    pub rules: &'a Rules,
    /// Now, for a stream that hasn't ended.
    pub now_ms: u64,
    /// How each platform's VOD treats a stop that kept the broadcast.
    pub vod_rules: &'a VodRules,
    /// Where Twitch placed the stream's markers in its VOD.
    pub twitch_positions: Vec<VodPosition>,
}

impl Recap {
    /// The recap from `inputs`, keeping the edits and posts of `previous` (the same stream's
    /// saved recap) if there is one.
    pub fn compose(inputs: Inputs<'_>, previous: Option<&Recap>) -> Self {
        let Inputs {
            session,
            timeline,
            goals,
            markers,
            tracks,
            chatters,
            scene_names,
            rules,
            now_ms,
            vod_rules,
            twitch_positions,
        } = inputs;
        let started_ms = timeline.started_ms().unwrap_or(session.id);
        let ended_ms = timeline.ended_ms();
        let end = ended_ms.unwrap_or(now_ms).max(started_ms);
        let mut points = timeline.scene_points(scene_names, rules);
        points.extend(markers);
        points.extend(tracks);
        let vods = split(VodInputs {
            timeline,
            started_ms,
            end_ms: end,
            points: &points,
            rules,
            vod_rules,
            twitch_positions: &twitch_positions,
        });
        let built = first_youtube(&vods);
        let summary = Summary::of(session)
            .with_goals(goals)
            .with_chatters(chatters, rules);
        let duration_secs = (end - started_ms) / 1000;
        let generated = generate_drafts(&summary, &built, duration_secs);
        let edits = previous.map(|p| p.edits.clone()).unwrap_or_default();
        Self {
            session: session.id,
            live: ended_ms.is_none(),
            started_ms,
            ended_ms,
            duration_secs,
            summary,
            not_recorded: NOT_RECORDED.iter().map(|s| (*s).to_owned()).collect(),
            chapters: built.chapters,
            chapter_notes: built.notes,
            youtube_ok: built.youtube_ok,
            youtube_videos: timeline.videos(),
            drafts: edits.apply(generated),
            edits,
            posted: previous.map(|p| p.posted.clone()).unwrap_or_default(),
            vods,
        }
    }

    /// The chapter lines to write to YouTube video `id`: the `youtube` draft (edited or not)
    /// for the first YouTube VOD's videos and any video the recap doesn't know, else the
    /// generated lines of the VOD that went to it. `Err` when that VOD's chapters don't meet
    /// YouTube's rules.
    pub fn youtube_text_for(&self, id: &str) -> Result<String, String> {
        let later = self
            .vods
            .iter()
            .filter(|v| v.platform == Platform::Youtube && v.part > 1)
            .find(|v| v.video_ids.iter().any(|v| v == id));
        let text = match later {
            Some(v) => v.text.trim().to_owned(),
            None => self.drafts.youtube.trim().to_owned(),
        };
        parse_chapters(&text).map(|_| text)
    }

    /// Sets (or, with `None` in an [`Edits`] field left out, keeps) the edits, and the drafts
    /// with them. `clear` names drafts to put back to the generated text.
    pub fn edit(&mut self, change: Edits, clear: &[String], generated: Drafts) {
        if change.youtube.is_some() {
            self.edits.youtube = change.youtube;
        }
        if change.twitch.is_some() {
            self.edits.twitch = change.twitch;
        }
        if change.discord.is_some() {
            self.edits.discord = change.discord;
        }
        for c in clear {
            match c.as_str() {
                "youtube" => self.edits.youtube = None,
                "twitch" => self.edits.twitch = None,
                "discord" => self.edits.discord = None,
                _ => {}
            }
        }
        self.drafts = self.edits.apply(generated);
    }

    /// The drafts as generated, without edits.
    pub fn generated(&self) -> Drafts {
        generate_drafts(
            &self.summary,
            &Built {
                chapters: self.chapters.clone(),
                notes: Vec::new(),
                youtube_ok: self.youtube_ok,
            },
            self.duration_secs,
        )
    }
}

/// The first YouTube VOD's chapters, as the recap's own.
fn first_youtube(vods: &[Vod]) -> Built {
    vods.iter()
        .find(|v| v.platform == Platform::Youtube)
        .map(|v| Built {
            chapters: v.chapters.clone(),
            notes: v.chapter_notes.clone(),
            youtube_ok: v.youtube_ok,
        })
        .unwrap_or_default()
}

// ---------- drafts ----------

/// `2h 01m`, `45m`, `30s`.
pub fn duration(secs: u64) -> String {
    let (h, m) = (secs / 3600, secs / 60 % 60);
    match (h, m) {
        (0, 0) => format!("{secs}s"),
        (0, m) => format!("{m}m"),
        (h, m) => format!("{h}h {m:02}m"),
    }
}

/// `12.50 USD` from micros.
pub fn money(micros: u64, currency: &str) -> String {
    format!(
        "{}.{:02} {currency}",
        micros / 1_000_000,
        micros % 1_000_000 / 10_000
    )
}

fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// Up to `max` names, then "and N more".
fn name_list(names: &[Name], max: usize) -> String {
    let shown: Vec<&str> = names.iter().take(max).map(|n| n.display.as_str()).collect();
    let mut s = shown.join(", ");
    if names.len() > max {
        s.push_str(&format!(" and {} more", names.len() - max));
    }
    s
}

fn platform_name(p: Platform) -> &'static str {
    match p {
        Platform::Twitch => "Twitch",
        Platform::Youtube => "YouTube",
        Platform::External => "tips",
    }
}

/// Cuts `s` to at most `max` characters, on a character boundary, with `…` when cut.
fn cap(s: String, max: usize) -> String {
    if s.chars().count() <= max {
        return s;
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn money_line(t: &Tips) -> String {
    let amounts: Vec<String> = t.money.iter().map(|(c, m)| money(*m, c)).collect();
    if amounts.is_empty() {
        plural(t.count, "tip", "tips")
    } else {
        amounts.join(" + ")
    }
}

/// The three drafts from a summary and chapters.
pub fn generate_drafts(s: &Summary, built: &Built, duration_secs: u64) -> Drafts {
    let youtube = if built.youtube_ok {
        chapter_text(&built.chapters)
    } else {
        String::new()
    };

    // Twitch: one line.
    let mut bits = Vec::new();
    if s.followers.count > 0 {
        bits.push(plural(s.followers.count, "new follower", "new followers"));
    }
    if s.subs.count > 0 {
        bits.push(plural(s.subs.count, "sub", "subs and members"));
    }
    let gifts: u64 = s.gifters.iter().map(|g| g.count).sum();
    if gifts > 0 {
        let top = &s.gifters[0];
        bits.push(format!(
            "{} (top gifter: {})",
            plural(gifts, "gifted sub", "gifted subs"),
            top.display
        ));
    }
    if s.cheers.bits > 0 {
        bits.push(plural(s.cheers.bits, "bit", "bits"));
    }
    if !s.raiders.is_empty() {
        let r: Vec<String> = s
            .raiders
            .iter()
            .map(|r| format!("{} ({})", r.from, r.viewers))
            .collect();
        bits.push(format!("raided by {}", r.join(", ")));
    }
    let reached: Vec<String> = s
        .goals
        .iter()
        .filter(|g| g.reached)
        .map(|g| g.name())
        .collect();
    if !reached.is_empty() {
        bits.push(format!("goals hit: {}", reached.join(", ")));
    }
    if !s.top_chatters.is_empty() {
        let top: Vec<&str> = s
            .top_chatters
            .iter()
            .take(3)
            .map(|c| c.display.as_str())
            .collect();
        bits.push(format!("most chatty: {}", top.join(", ")));
    }
    let mut twitch = format!("Stream recap: {} live", duration(duration_secs));
    if !bits.is_empty() {
        twitch.push_str(" — ");
        twitch.push_str(&bits.join(", "));
    }
    twitch.push_str(". Thanks for hanging out.");
    let twitch = cap(twitch, TWITCH_MAX);

    // Discord: Markdown, a line per thing.
    let mut d = vec![format!(
        "**Stream recap** — {} live",
        duration(duration_secs)
    )];
    let people = |label: &str, p: &People| {
        let names = name_list(&p.names, 10);
        if names.is_empty() {
            format!("{label}: {}", p.count)
        } else {
            format!("{label}: {} — {names}", p.count)
        }
    };
    if s.followers.count > 0 {
        d.push(people("New followers", &s.followers));
    }
    if s.subs.count > 0 {
        d.push(people("Subs and members", &s.subs));
    }
    if s.patrons.count > 0 {
        d.push(people("New patrons", &s.patrons));
    }
    if gifts > 0 {
        let g: Vec<String> = s
            .gifters
            .iter()
            .take(10)
            .map(|g| format!("{} ({})", g.display, g.count))
            .collect();
        d.push(format!("Gifted subs: {gifts} — {}", g.join(", ")));
    }
    if s.cheers.bits > 0 {
        let names = name_list(&s.cheers.names, 10);
        d.push(if names.is_empty() {
            format!("Cheers: {} bits", s.cheers.bits)
        } else {
            format!("Cheers: {} bits — {names}", s.cheers.bits)
        });
    }
    for t in &s.tips {
        let names = name_list(&t.names, 10);
        let head = format!("Tips on {}: {}", platform_name(t.platform), money_line(t));
        d.push(if t.platform == Platform::External {
            format!("Tips: {}{}", money_line(t), dash(&names))
        } else {
            format!("{head}{}", dash(&names))
        });
    }
    if !s.raiders.is_empty() {
        let r: Vec<String> = s
            .raiders
            .iter()
            .map(|r| format!("{} ({} viewers)", r.from, r.viewers))
            .collect();
        d.push(format!("Raids: {}", r.join(", ")));
    }
    if !reached.is_empty() {
        d.push(format!("Goals reached: {}", reached.join(", ")));
    }
    if !s.top_chatters.is_empty() {
        let c: Vec<String> = s
            .top_chatters
            .iter()
            .map(|c| format!("{} ({})", c.display, c.messages))
            .collect();
        d.push(format!("Top chatters: {}", c.join(", ")));
    }
    if !built.chapters.is_empty() && built.youtube_ok {
        d.push(String::new());
        d.push("**Chapters**".into());
        d.push(chapter_text(&built.chapters));
    }
    let discord = cap(d.join("\n"), DISCORD_MAX);
    Drafts {
        youtube,
        twitch,
        discord,
    }
}

fn dash(names: &str) -> String {
    if names.is_empty() {
        String::new()
    } else {
        format!(" — {names}")
    }
}

// ---------- the store ----------

/// What the list of recaps shows for one: enough to pick it, not the whole thing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Listing {
    pub session: u64,
    pub live: bool,
    pub started_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_ms: Option<u64>,
    pub duration_secs: u64,
    pub chapters: usize,
    pub youtube_ok: bool,
    pub posted: bool,
}

impl Listing {
    pub fn of(r: &Recap) -> Self {
        Self {
            session: r.session,
            live: r.live,
            started_ms: r.started_ms,
            ended_ms: r.ended_ms,
            duration_secs: r.duration_secs,
            chapters: r.chapters.len(),
            youtube_ok: r.youtube_ok,
            posted: !r.posted.is_empty(),
        }
    }
}

/// Recaps and timelines on disk: `<dir>/<session>.timeline.jsonl` (appended as the stream
/// goes), `<dir>/<session>.chatters.json` (who chatted and how much, never what: see
/// [`crate::chatters`]; written whole on a timer while live) and `<dir>/<session>.json` (the
/// recap, written whole when the stream ends and on every edit or post).
#[derive(Debug, Clone)]
pub struct Recaps {
    dir: PathBuf,
}

impl Recaps {
    /// The store in `dir`, made if it isn't there.
    pub fn open(dir: impl Into<PathBuf>) -> std::io::Result<Self> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn timeline_path(&self, session: u64) -> PathBuf {
        self.dir.join(format!("{session}.timeline.jsonl"))
    }

    fn recap_path(&self, session: u64) -> PathBuf {
        self.dir.join(format!("{session}.json"))
    }

    /// Where a stream's chatter counts are kept.
    pub fn chatters_path(&self, session: u64) -> PathBuf {
        self.dir.join(format!("{session}.chatters.json"))
    }

    /// Writes a stream's chatter counts whole, through a temporary file, and marks them saved.
    pub fn save_chatters(&self, c: &mut Chatters) -> std::io::Result<()> {
        let path = self.chatters_path(c.session());
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, c.to_bytes())?;
        std::fs::rename(&tmp, &path)?;
        c.mark_saved();
        Ok(())
    }

    /// A stream's saved chatter counts, if there are any this engine can read.
    pub fn load_chatters(&self, session: u64) -> Option<Chatters> {
        let bytes = std::fs::read(self.chatters_path(session)).ok()?;
        Chatters::from_bytes(&bytes).filter(|c| c.session() == session)
    }

    /// Deletes the chatter counts of streams that started before `before_ms`, except the open
    /// stream's; returns how many files went. A session's id is when it started, so the file's
    /// name says how old it is. Recaps and timelines stay.
    pub fn prune_chatters(&self, before_ms: u64, open: Option<u64>) -> std::io::Result<usize> {
        let mut gone = 0;
        for e in std::fs::read_dir(&self.dir)? {
            let e = e?;
            let name = e.file_name();
            let session = name.to_str().and_then(|n| {
                // A crash mid-write can leave the temporary file behind.
                n.strip_suffix(".tmp")
                    .unwrap_or(n)
                    .strip_suffix(".chatters.json")?
                    .parse::<u64>()
                    .ok()
            });
            if session.is_some_and(|s| s < before_ms && Some(s) != open) {
                std::fs::remove_file(e.path())?;
                gone += 1;
            }
        }
        Ok(gone)
    }

    /// Adds `mark` to the stream's timeline.
    pub fn mark(&self, session: u64, mark: &Mark) -> std::io::Result<()> {
        let mut line = serde_json::to_vec(mark).expect("a mark always serializes");
        line.push(b'\n');
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.timeline_path(session))?;
        f.write_all(&line)?;
        f.sync_data()
    }

    /// The stream's timeline (empty if none was kept).
    pub fn timeline(&self, session: u64) -> Timeline {
        std::fs::read(self.timeline_path(session))
            .map(|b| Timeline::parse(&b))
            .unwrap_or_default()
    }

    /// Writes the recap whole, through a temporary file, so a crash leaves the old one.
    pub fn save(&self, r: &Recap) -> std::io::Result<()> {
        let path = self.recap_path(r.session);
        let tmp = path.with_extension("json.tmp");
        std::fs::write(
            &tmp,
            serde_json::to_vec_pretty(r).expect("a recap always serializes"),
        )?;
        std::fs::rename(&tmp, &path)
    }

    /// A saved recap.
    pub fn load(&self, session: u64) -> Option<Recap> {
        let bytes = std::fs::read(self.recap_path(session)).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Every saved recap, newest first.
    pub fn list(&self) -> Vec<Recap> {
        let mut ids: Vec<u64> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .filter_map(|e| {
                let name = e.ok()?.file_name();
                let name = name.to_str()?;
                name.strip_suffix(".json")?.parse().ok()
            })
            .collect();
        ids.sort_unstable_by(|a, b| b.cmp(a));
        ids.into_iter().filter_map(|id| self.load(id)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scene(at_s: u64, title: &str) -> Point {
        Point {
            at_ms: 1_000_000 + at_s * 1000,
            title: title.into(),
            source: Source::Scene,
        }
    }

    fn marker(at_s: u64, title: &str) -> Point {
        Point {
            source: Source::Marker,
            ..scene(at_s, title)
        }
    }

    fn build(end_s: u64, points: Vec<Point>, min: u64) -> Built {
        build_chapters(
            1_000_000,
            1_000_000 + end_s * 1000,
            points,
            &Rules {
                min_scene_secs: min,
                auto_switches: false,
                ..Rules::default()
            },
        )
    }

    fn lines(b: &Built) -> Vec<String> {
        b.chapters
            .iter()
            .map(|c| format!("{} {}", timestamp(c.at_secs), c.title))
            .collect()
    }

    #[test]
    fn timestamps_read_and_write_both_ways() {
        for (s, t) in [
            (0, "0:00"),
            (65, "1:05"),
            (3600, "1:00:00"),
            (3723, "1:02:03"),
        ] {
            assert_eq!(timestamp(s), t);
            assert_eq!(parse_timestamp(t), Some(s));
        }
        assert_eq!(parse_timestamp("00:10"), Some(10));
        for bad in ["", "1", "1:60", "a:00", "1:2:3:4", "123:00"] {
            assert_eq!(parse_timestamp(bad), None, "{bad}");
        }
    }

    #[test]
    fn short_scene_hops_fold_into_the_chapter_before() {
        let b = build(
            3600,
            vec![
                scene(0, "Starting soon"),
                scene(5, "Bench"),
                scene(600, "Overhead"),
                scene(615, "Bench"), // a 15 s hop to the overhead and back
                scene(1800, "Scope"),
                scene(3000, "Outro"),
            ],
            60,
        );
        assert_eq!(
            lines(&b),
            ["0:00 Bench", "30:00 Scope", "50:00 Outro"],
            "{b:?}"
        );
        assert!(b.youtube_ok);
        assert!(b.notes.is_empty(), "scene hops aren't worth a note");
    }

    #[test]
    fn the_first_chapter_is_at_zero_and_a_short_ending_folds_back() {
        let b = build(
            1200,
            vec![
                scene(30, "Bench"),
                scene(400, "Scope"),
                scene(800, "Bench"),
                scene(1195, "Outro"),
            ],
            60,
        );
        // Nothing at 0:00 → "Start" until 0:30, which is a hop and goes; Outro is 5 s.
        assert_eq!(lines(&b), ["0:00 Bench", "6:40 Scope", "13:20 Bench"]);
    }

    #[test]
    fn markers_outrank_scenes_and_keep_youtubes_ten_seconds() {
        let b = build(
            3600,
            vec![
                scene(0, "Bench"),
                marker(4, "Intro"), // 0:04 beats the 0:00 scene, moves to 0:00
                marker(900, "Power supply"), // a scene 3 s later goes, not the marker
                scene(903, "Scope"),
                marker(2000, "Caps"),
                marker(2005, "More caps"), // two markers 5 s apart: the first stays
                scene(3590, "Outro"),      // 10 s: long enough for YouTube, short for a scene
            ],
            60,
        );
        assert_eq!(
            lines(&b),
            ["0:00 Intro", "15:00 Power supply", "33:20 Caps"],
            "{b:?}"
        );
        assert_eq!(b.notes.len(), 1, "{:?}", b.notes);
        assert!(b.notes[0].contains("More caps"));
        for w in b.chapters.windows(2) {
            assert!(w[1].at_secs - w[0].at_secs >= YOUTUBE_MIN_SECS);
        }
    }

    #[test]
    fn fewer_than_three_chapters_isnt_for_youtube() {
        let b = build(600, vec![scene(0, "Bench"), scene(300, "Scope")], 60);
        assert_eq!(b.chapters.len(), 2);
        assert!(!b.youtube_ok);
        assert!(b.notes.iter().any(|n| n.contains("at least 3")));
        let none = build(600, vec![], 60);
        assert!(none.chapters.is_empty() && !none.youtube_ok);
    }

    #[test]
    fn titles_lose_newlines_and_angle_brackets() {
        assert_eq!(clean_title("  Fix <the>\nPSU  "), "Fix the PSU");
        assert_eq!(clean_title(&"x".repeat(300)).len(), MAX_TITLE);
    }

    #[test]
    fn chapter_text_is_checked_against_youtubes_rules() {
        assert!(parse_chapters("0:00 A\n0:10 B\n1:00:00 C").is_ok());
        let cases = [
            ("0:05 A\n0:20 B\n0:40 C", "0:00"),
            ("0:00 A\n0:09 B\n0:40 C", "10 s"),
            ("0:00 A\n0:10 B", "at least 3"),
            ("0:00 A\nB\n0:40 C", "doesn't start with a time"),
            ("0:00 A\n0:10 <B>\n0:40 C", "< or >"),
            ("0:00 A\n0:10\n0:40 C", "no title"),
        ];
        for (text, why) in cases {
            let e = parse_chapters(text).unwrap_err();
            assert!(e.contains(why), "{text:?}: {e}");
        }
    }

    #[test]
    fn the_block_appends_replaces_and_comes_out_without_touching_the_rest() {
        let original = "Fixing a Marantz 2230.\n\nParts: https://example.com/parts";
        let one = set_block(original, Some("0:00 A\n0:10 B\n0:20 C")).unwrap();
        assert!(one.starts_with(original));
        assert!(one.ends_with(&format!("0:20 C\n{BLOCK_END}")));
        // Someone adds a line after the block in Studio; replacing keeps it.
        let edited = format!("{one}\n\nSupport: https://example.com/tip");
        let two = set_block(&edited, Some("0:00 X\n0:30 Y\n1:00 Z")).unwrap();
        assert_eq!(
            two,
            format!(
                "{original}\n\n{BLOCK_START}\n0:00 X\n0:30 Y\n1:00 Z\n{BLOCK_END}\n\nSupport: https://example.com/tip"
            )
        );
        assert!(!two.contains("0:10 B"));
        // Taking it out gives back what was around it.
        let out = set_block(&two, None).unwrap();
        assert_eq!(
            out,
            format!("{original}\n\nSupport: https://example.com/tip")
        );
        assert_eq!(set_block(&one, None).unwrap(), original);
        // Setting the same chapters twice changes nothing.
        assert_eq!(
            set_block(&two, Some("0:00 X\n0:30 Y\n1:00 Z")).unwrap(),
            two
        );
        // An empty description gets the block alone.
        assert_eq!(
            set_block("", Some("0:00 A")).unwrap(),
            format!("{BLOCK_START}\n0:00 A\n{BLOCK_END}")
        );
    }

    #[test]
    fn a_broken_block_or_a_long_description_is_refused() {
        let broken = format!("Hi\n{BLOCK_START}\n0:00 A");
        assert!(
            set_block(&broken, Some("0:00 B"))
                .unwrap_err()
                .contains("no")
        );
        // The start text mid-line isn't a block.
        let inline = format!("see {BLOCK_START} below");
        assert!(
            set_block(&inline, Some("0:00 A"))
                .unwrap()
                .starts_with(&inline)
        );
        let long = "x".repeat(MAX_DESCRIPTION - 10);
        assert!(set_block(&long, Some("0:00 A\n0:10 B\n0:20 C")).is_err());
    }

    #[test]
    fn the_timeline_reads_back_and_skips_a_torn_line() {
        let dir = std::env::temp_dir().join(format!("cw-recap-tl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let r = Recaps::open(&dir).unwrap();
        r.mark(
            7,
            &Mark::Live {
                at_ms: 10,
                scene: Some("bench".into()),
            },
        )
        .unwrap();
        r.mark(
            7,
            &Mark::Scene {
                at_ms: 20,
                scene: "scope".into(),
                auto: true,
            },
        )
        .unwrap();
        r.mark(
            7,
            &Mark::Video {
                at_ms: 21,
                id: "v1".into(),
            },
        )
        .unwrap();
        r.mark(
            7,
            &Mark::Video {
                at_ms: 22,
                id: "v1".into(),
            },
        )
        .unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(dir.join("7.timeline.jsonl"))
            .unwrap()
            .write_all(b"{\"t\":\"sce")
            .unwrap();
        let t = r.timeline(7);
        assert_eq!(t.marks.len(), 4);
        assert_eq!(t.started_ms(), Some(10));
        assert_eq!(t.videos(), ["v1"]);
        let names = BTreeMap::from([("bench".to_string(), "Bench".to_string())]);
        let manual = t.scene_points(&names, &Rules::default());
        assert_eq!(manual.len(), 1, "the auto switch is left out");
        assert_eq!(manual[0].title, "Bench");
        let all = t.scene_points(
            &names,
            &Rules {
                auto_switches: true,
                ..Rules::default()
            },
        );
        assert_eq!(all[1].title, "scope", "no name: the id");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rules_come_from_the_config() {
        let t: toml::Table =
            toml::from_str("[recap]\nmin_chapter_secs = 120\nauto_switch_chapters = true").unwrap();
        let (r, p) = Rules::from_config(&t);
        assert!(p.is_empty());
        assert_eq!(r.min_scene_secs, 120);
        assert!(r.auto_switches);
        let t: toml::Table = toml::from_str("[recap]\nmin_chapter_secs = 3").unwrap();
        let (r, p) = Rules::from_config(&t);
        assert_eq!(r.min_scene_secs, DEFAULT_SCENE_SECS);
        assert_eq!(p.len(), 1);
    }
}
