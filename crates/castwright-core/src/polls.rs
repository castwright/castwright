// SPDX-License-Identifier: AGPL-3.0-or-later
//! Polls on Twitch and YouTube at once, with one combined result (#443).
//!
//! No network code here. The engine opens the poll on each platform, feeds back the counts
//! each one reports ([`PollUpdate`]) and the chat votes it reads ([`Polls::chat_vote`]); this
//! adds them up and says who won.
//!
//! - **One poll at a time.** Starting a second while the first is open is refused.
//! - **The limits are the shorter of the two platforms'**: Twitch's question (60) and option
//!   (25) lengths, YouTube's option count (4), Twitch's duration range (15 s – 30 min). A poll
//!   that passes [`PollSpec::check`] is never rejected for its shape by either platform.
//! - **A platform that couldn't open the poll is missing, not fatal.** The poll runs on the
//!   other one and says which is missing and why ([`Missing`]). With neither, it doesn't start.
//! - **Twitch without native polls counts chat votes**: `1`–`4` in chat, one vote per user,
//!   the last one counts. Native polls need Affiliate or Partner.
//! - **The engine's timer ends the poll**, on both platforms at once. A platform's final tally
//!   can come after that; it still updates the result.
//! - **A tie is reported as a tie.** Nothing breaks it.

use std::collections::{HashMap, VecDeque};

use serde::{Deserialize, Serialize};

/// The longest question: Twitch's limit (YouTube's is 100).
pub const MAX_QUESTION: usize = 60;
/// The longest option: Twitch's limit (YouTube's is 35).
pub const MAX_OPTION: usize = 25;
pub const MIN_OPTIONS: usize = 2;
/// YouTube's limit (Twitch's is 5).
pub const MAX_OPTIONS: usize = 4;
/// Twitch's shortest poll.
pub const MIN_DURATION_S: u32 = 15;
/// Twitch's longest poll.
pub const MAX_DURATION_S: u32 = 1800;
/// How many ended polls are kept for re-running.
pub const RECENT: usize = 5;

/// The limits, as `polls.get` shows them so a client can count characters as they're typed.
pub fn limits_json() -> serde_json::Value {
    serde_json::json!({
        "question": MAX_QUESTION,
        "option": MAX_OPTION,
        "min_options": MIN_OPTIONS,
        "max_options": MAX_OPTIONS,
        "min_duration_s": MIN_DURATION_S,
        "max_duration_s": MAX_DURATION_S,
    })
}

/// What to ask: `polls.start`'s params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PollSpec {
    pub question: String,
    pub options: Vec<String>,
    pub duration_s: u32,
}

impl PollSpec {
    /// Trimmed, the way it's sent to the platforms.
    pub fn trimmed(&self) -> Self {
        Self {
            question: self.question.trim().to_string(),
            options: self.options.iter().map(|o| o.trim().to_string()).collect(),
            duration_s: self.duration_s,
        }
    }

    /// Whether both platforms will take it. Counts characters, not bytes, after trimming.
    pub fn check(&self) -> Result<(), String> {
        let s = self.trimmed();
        let q = s.question.chars().count();
        if q == 0 {
            return Err("the question is empty".into());
        }
        if q > MAX_QUESTION {
            return Err(format!(
                "the question is {q} characters; Twitch takes at most {MAX_QUESTION}"
            ));
        }
        if !(MIN_OPTIONS..=MAX_OPTIONS).contains(&s.options.len()) {
            return Err(format!(
                "a poll has {MIN_OPTIONS} to {MAX_OPTIONS} options, not {}",
                s.options.len()
            ));
        }
        for (i, o) in s.options.iter().enumerate() {
            let n = o.chars().count();
            if n == 0 {
                return Err(format!("option {} is empty", i + 1));
            }
            if n > MAX_OPTION {
                return Err(format!(
                    "option {} is {n} characters; Twitch takes at most {MAX_OPTION}",
                    i + 1
                ));
            }
        }
        if !(MIN_DURATION_S..=MAX_DURATION_S).contains(&self.duration_s) {
            return Err(format!(
                "a poll runs {MIN_DURATION_S} s to {MAX_DURATION_S} s, not {} s",
                self.duration_s
            ));
        }
        Ok(())
    }
}

/// Where a poll runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Twitch,
    Youtube,
}

impl Side {
    pub const ALL: [Side; 2] = [Side::Twitch, Side::Youtube];
}

/// How a platform takes votes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// The platform's own poll.
    Native,
    /// `1`–`4` typed in chat (Twitch without Affiliate or Partner).
    Chat,
}

/// Why a platform isn't in the poll. `code` is for clients to pick a warning by:
/// `sign_in_again` (Twitch's sign-in predates polls), `not_signed_in`, `not_live` (YouTube
/// has no live chat), `no_chat` (Twitch can't run its own polls and nothing reads its chat
/// for votes), `off` (platforms are off on this engine), `failed` (anything else; `message`
/// says what).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Missing {
    pub code: String,
    pub message: String,
}

impl Missing {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

/// A platform opened the poll.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opened {
    pub mode: Mode,
    /// The platform's poll id; `None` for chat votes.
    pub platform_id: Option<String>,
}

/// What a platform reports: its counts for poll `platform_id`, in option order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollUpdate {
    pub platform: Side,
    pub platform_id: String,
    pub counts: Vec<u64>,
    /// The platform closed it: these are its final counts.
    pub closed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Open,
    Ended,
}

/// One platform's part of a poll.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlatformPoll {
    pub platform: Side,
    /// `running`, `closed` (the platform ended its part) or `missing`.
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<Mode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing: Option<Missing>,
    pub counts: Vec<u64>,
    #[serde(skip)]
    pub platform_id: Option<String>,
    /// Chat votes by user id: the option each last voted for.
    #[serde(skip)]
    votes: HashMap<String, usize>,
}

/// Who won. `winners` holds the option indexes with the most votes: one is a win, more is a
/// tie, none means nobody voted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Outcome {
    pub winners: Vec<usize>,
    pub tie: bool,
}

/// A poll and its counts: the `poll` event's `poll`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Poll {
    pub id: String,
    pub question: String,
    pub options: Vec<String>,
    pub duration_s: u32,
    pub state: State,
    pub started_ms: u64,
    /// When the timer ends it.
    pub ends_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_ms: Option<u64>,
    pub platforms: Vec<PlatformPoll>,
    /// Both platforms added up, per option.
    pub counts: Vec<u64>,
    pub total: u64,
    /// Once it's ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Outcome>,
}

impl Poll {
    pub fn spec(&self) -> PollSpec {
        PollSpec {
            question: self.question.clone(),
            options: self.options.clone(),
            duration_s: self.duration_s,
        }
    }

    pub fn platform(&self, side: Side) -> Option<&PlatformPoll> {
        self.platforms.iter().find(|p| p.platform == side)
    }

    fn platform_mut(&mut self, side: Side) -> Option<&mut PlatformPoll> {
        self.platforms.iter_mut().find(|p| p.platform == side)
    }

    /// Adds up the platforms, and once ended, names the winner.
    fn recount(&mut self) {
        let n = self.options.len();
        let mut counts = vec![0u64; n];
        for p in &self.platforms {
            for (c, v) in counts.iter_mut().zip(&p.counts) {
                *c += v;
            }
        }
        self.total = counts.iter().sum();
        self.counts = counts;
        self.result = (self.state == State::Ended).then(|| outcome(&self.counts));
    }

    /// The platforms to close on ending: each native part still running, and its poll id.
    pub fn to_close(&self) -> Vec<(Side, String)> {
        self.platforms
            .iter()
            .filter(|p| p.state == "running" && p.mode == Some(Mode::Native))
            .filter_map(|p| p.platform_id.clone().map(|id| (p.platform, id)))
            .collect()
    }
}

/// The winners of `counts`.
pub fn outcome(counts: &[u64]) -> Outcome {
    let top = counts.iter().copied().max().unwrap_or(0);
    let winners: Vec<usize> = if top == 0 {
        Vec::new()
    } else {
        (0..counts.len()).filter(|i| counts[*i] == top).collect()
    };
    Outcome {
        tie: winners.len() > 1,
        winners,
    }
}

/// Why a poll can't start or end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PollError {
    /// The spec breaks a limit; says which.
    Invalid(String),
    /// A poll is open (or starting) already.
    Busy,
    /// No poll is open.
    NotOpen,
    /// No platform could open it; says why for each.
    NowhereToRun(Vec<(Side, Missing)>),
}

impl std::fmt::Display for PollError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(m) => f.write_str(m),
            Self::Busy => f.write_str("a poll is already running; end it first"),
            Self::NotOpen => f.write_str("no poll is running"),
            Self::NowhereToRun(why) => {
                f.write_str("the poll couldn't start on either platform: ")?;
                let parts: Vec<String> = why
                    .iter()
                    .map(|(s, m)| {
                        let name = match s {
                            Side::Twitch => "Twitch",
                            Side::Youtube => "YouTube",
                        };
                        format!("{name}: {}", m.message)
                    })
                    .collect();
                f.write_str(&parts.join("; "))
            }
        }
    }
}

/// The poll, the last few ended ones, and whether one is being started.
#[derive(Debug, Default)]
pub struct Polls {
    /// The open poll, or the last one, ended, until the next starts.
    current: Option<Poll>,
    recent: VecDeque<Poll>,
    /// A start is between [`Polls::reserve`] and [`Polls::begin`]: the platforms are being
    /// asked, and another start is refused.
    starting: bool,
    next: u64,
}

impl Polls {
    pub fn current(&self) -> Option<&Poll> {
        self.current.as_ref()
    }

    /// The open poll, if one is.
    pub fn open(&self) -> Option<&Poll> {
        self.current.as_ref().filter(|p| p.state == State::Open)
    }

    /// Ended polls, newest first, the current one included once it's ended.
    pub fn recent(&self) -> Vec<&Poll> {
        self.current
            .iter()
            .filter(|p| p.state == State::Ended)
            .chain(self.recent.iter())
            .take(RECENT)
            .collect()
    }

    /// Checks `spec` and holds the slot while the platforms are asked: a second start is
    /// refused until [`Polls::begin`] or [`Polls::release`].
    pub fn reserve(&mut self, spec: &PollSpec) -> Result<PollSpec, PollError> {
        spec.check().map_err(PollError::Invalid)?;
        if self.starting || self.open().is_some() {
            return Err(PollError::Busy);
        }
        self.starting = true;
        Ok(spec.trimmed())
    }

    /// Gives the slot back without starting.
    pub fn release(&mut self) {
        self.starting = false;
    }

    /// Starts `spec` with what each platform said, `now_ms`. With no platform open, it
    /// doesn't start.
    pub fn begin(
        &mut self,
        spec: PollSpec,
        outcomes: Vec<(Side, Result<Opened, Missing>)>,
        now_ms: u64,
    ) -> Result<&Poll, PollError> {
        self.starting = false;
        if outcomes.iter().all(|(_, r)| r.is_err()) {
            return Err(PollError::NowhereToRun(
                outcomes
                    .into_iter()
                    .filter_map(|(s, r)| r.err().map(|m| (s, m)))
                    .collect(),
            ));
        }
        let n = spec.options.len();
        let platforms = outcomes
            .into_iter()
            .map(|(side, r)| match r {
                Ok(o) => PlatformPoll {
                    platform: side,
                    state: "running",
                    mode: Some(o.mode),
                    missing: None,
                    counts: vec![0; n],
                    platform_id: o.platform_id,
                    votes: HashMap::new(),
                },
                Err(m) => PlatformPoll {
                    platform: side,
                    state: "missing",
                    mode: None,
                    missing: Some(m),
                    counts: vec![0; n],
                    platform_id: None,
                    votes: HashMap::new(),
                },
            })
            .collect();
        self.next += 1;
        let mut poll = Poll {
            id: format!("poll-{now_ms}-{}", self.next),
            question: spec.question,
            options: spec.options,
            duration_s: spec.duration_s,
            state: State::Open,
            started_ms: now_ms,
            ends_ms: now_ms + u64::from(spec.duration_s) * 1000,
            ended_ms: None,
            platforms,
            counts: vec![0; n],
            total: 0,
            result: None,
        };
        poll.recount();
        if let Some(old) = self.current.replace(poll) {
            self.recent.push_front(old);
            self.recent.truncate(RECENT);
        }
        Ok(self.current.as_ref().unwrap())
    }

    /// Ends the open poll (`id`, when given, must be it) at `now_ms`. Returns it, ended:
    /// [`Poll::to_close`] says what's left to close on the platforms.
    pub fn end(&mut self, id: Option<&str>, now_ms: u64) -> Result<&Poll, PollError> {
        let poll = self
            .current
            .as_mut()
            .filter(|p| p.state == State::Open && id.is_none_or(|id| p.id == id))
            .ok_or(PollError::NotOpen)?;
        poll.state = State::Ended;
        poll.ended_ms = Some(now_ms);
        poll.recount();
        Ok(poll)
    }

    /// A platform's counts. Applies to the current poll, open or just ended (a final tally
    /// comes after the timer). `true` when anything changed.
    pub fn update(&mut self, u: &PollUpdate) -> bool {
        let Some(poll) = self.current.as_mut() else {
            return false;
        };
        let n = poll.options.len();
        let Some(p) = poll.platform_mut(u.platform) else {
            return false;
        };
        if p.platform_id.as_deref() != Some(u.platform_id.as_str()) {
            return false;
        }
        // A progress read before the platform closed it, arriving after: the final counts
        // stand.
        if p.state == "closed" && !u.closed {
            return false;
        }
        let mut counts = u.counts.clone();
        counts.resize(n, 0);
        let state = if u.closed { "closed" } else { p.state };
        if p.counts == counts && p.state == state {
            return false;
        }
        p.counts = counts;
        p.state = state;
        poll.recount();
        true
    }

    /// A chat message on `platform` from `user`: a vote when the open poll counts chat votes
    /// there and the text is an option's number. The last vote per user counts. `true` when
    /// the counts changed.
    pub fn chat_vote(&mut self, platform: Side, user: &str, text: &str) -> bool {
        let Some(poll) = self.current.as_mut().filter(|p| p.state == State::Open) else {
            return false;
        };
        let n = poll.options.len();
        let Some(p) = poll
            .platform_mut(platform)
            .filter(|p| p.mode == Some(Mode::Chat) && p.state == "running")
        else {
            return false;
        };
        let Some(choice) = vote_in(text, n) else {
            return false;
        };
        if user.is_empty() || p.votes.get(user) == Some(&choice) {
            return false;
        }
        p.votes.insert(user.to_string(), choice);
        let mut counts = vec![0u64; n];
        for v in p.votes.values() {
            counts[*v] += 1;
        }
        p.counts = counts;
        poll.recount();
        true
    }
}

/// `"2"` (or `" 2 "`, `"#2"`) → option index 1, for a poll with `n` options.
fn vote_in(text: &str, n: usize) -> Option<usize> {
    let t = text.trim();
    let t = t.strip_prefix('#').unwrap_or(t);
    let v: usize = t.parse().ok()?;
    (1..=n).contains(&v).then(|| v - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(options: &[&str]) -> PollSpec {
        PollSpec {
            question: "Which drop next?".into(),
            options: options.iter().map(|s| s.to_string()).collect(),
            duration_s: 60,
        }
    }

    fn native(id: &str) -> Result<Opened, Missing> {
        Ok(Opened {
            mode: Mode::Native,
            platform_id: Some(id.into()),
        })
    }

    fn chat() -> Result<Opened, Missing> {
        Ok(Opened {
            mode: Mode::Chat,
            platform_id: None,
        })
    }

    fn update(platform: Side, id: &str, counts: &[u64], closed: bool) -> PollUpdate {
        PollUpdate {
            platform,
            platform_id: id.into(),
            counts: counts.to_vec(),
            closed,
        }
    }

    #[test]
    fn limits_are_the_shorter_platforms() {
        assert_eq!(spec(&["a", "b"]).check(), Ok(()));
        assert!(spec(&["a"]).check().is_err(), "one option");
        assert!(spec(&["a", "b", "c", "d", "e"]).check().is_err(), "five");
        let mut s = spec(&["a", "b"]);
        s.question = "q".repeat(61);
        assert!(s.check().unwrap_err().contains("60"));
        s.question = "é".repeat(60);
        assert_eq!(s.check(), Ok(()), "characters, not bytes");
        s.options[1] = "o".repeat(26);
        assert!(s.check().unwrap_err().contains("option 2"));
        s.options[1] = "   ".into();
        assert!(s.check().unwrap_err().contains("empty"));
        let mut s = spec(&["a", "b"]);
        s.duration_s = 14;
        assert!(s.check().is_err());
        s.duration_s = 1801;
        assert!(s.check().is_err());
        s.duration_s = 1800;
        assert_eq!(s.check(), Ok(()));
    }

    #[test]
    fn both_platforms_add_up_and_the_winner_is_named() {
        let mut p = Polls::default();
        let s = p.reserve(&spec(&["a", "b", "c"])).unwrap();
        p.begin(
            s,
            vec![
                (Side::Twitch, native("tw-1")),
                (Side::Youtube, native("yt-1")),
            ],
            1000,
        )
        .unwrap();
        assert!(p.update(&update(Side::Twitch, "tw-1", &[3, 1, 0], false)));
        assert!(p.update(&update(Side::Youtube, "yt-1", &[0, 4, 1], false)));
        assert!(
            !p.update(&update(Side::Youtube, "yt-other", &[9, 9, 9], false)),
            "another poll's counts"
        );
        let poll = p.current().unwrap();
        assert_eq!((poll.counts.clone(), poll.total), (vec![3, 5, 1], 9));
        assert_eq!(poll.result, None, "no result while open");
        assert_eq!(poll.ends_ms, 61_000);
        let ended = p.end(None, 61_000).unwrap();
        assert_eq!(
            ended.result,
            Some(Outcome {
                winners: vec![1],
                tie: false
            })
        );
        assert_eq!(
            ended.to_close(),
            vec![
                (Side::Twitch, "tw-1".to_string()),
                (Side::Youtube, "yt-1".to_string())
            ]
        );
        // A final tally after the timer still counts, and a late progress doesn't undo it.
        assert!(p.update(&update(Side::Twitch, "tw-1", &[6, 1, 0], true)));
        assert!(!p.update(&update(Side::Twitch, "tw-1", &[5, 1, 0], false)));
        let poll = p.current().unwrap();
        assert_eq!(poll.platform(Side::Twitch).unwrap().state, "closed");
        assert_eq!(poll.result.as_ref().unwrap().winners, vec![0]);
    }

    #[test]
    fn a_tie_is_a_tie_and_no_votes_is_no_winner() {
        assert_eq!(
            outcome(&[2, 2, 1]),
            Outcome {
                winners: vec![0, 1],
                tie: true
            }
        );
        assert_eq!(
            outcome(&[0, 0]),
            Outcome {
                winners: vec![],
                tie: false
            }
        );
    }

    #[test]
    fn one_poll_at_a_time() {
        let mut p = Polls::default();
        let s = p.reserve(&spec(&["a", "b"])).unwrap();
        assert_eq!(
            p.reserve(&spec(&["a", "b"])),
            Err(PollError::Busy),
            "while starting"
        );
        p.begin(s, vec![(Side::Twitch, native("1"))], 0).unwrap();
        assert_eq!(p.reserve(&spec(&["a", "b"])), Err(PollError::Busy));
        assert_eq!(p.end(Some("nope"), 5), Err(PollError::NotOpen));
        let id = p.current().unwrap().id.clone();
        p.end(Some(&id), 5).unwrap();
        assert_eq!(p.end(None, 6), Err(PollError::NotOpen));
        assert!(p.reserve(&spec(&["a", "b"])).is_ok());
        p.release();
        assert!(p.reserve(&spec(&["a", "b"])).is_ok(), "released");
    }

    #[test]
    fn a_missing_platform_says_why_and_neither_doesnt_start() {
        let mut p = Polls::default();
        let s = p.reserve(&spec(&["a", "b"])).unwrap();
        let poll = p
            .begin(
                s.clone(),
                vec![
                    (Side::Twitch, native("1")),
                    (
                        Side::Youtube,
                        Err(Missing::new("not_live", "YouTube isn't live")),
                    ),
                ],
                0,
            )
            .unwrap();
        let yt = poll.platform(Side::Youtube).unwrap();
        assert_eq!(yt.state, "missing");
        assert_eq!(yt.missing.as_ref().unwrap().code, "not_live");
        p.end(None, 1).unwrap();
        p.reserve(&s).unwrap();
        let e = p
            .begin(
                s.clone(),
                vec![
                    (
                        Side::Twitch,
                        Err(Missing::new("sign_in_again", "re-authorize")),
                    ),
                    (Side::Youtube, Err(Missing::new("not_live", "not live"))),
                ],
                2,
            )
            .unwrap_err();
        assert!(matches!(e, PollError::NowhereToRun(ref w) if w.len() == 2));
        assert!(e.to_string().contains("Twitch: re-authorize"));
        assert!(p.reserve(&s).is_ok(), "a failed start frees the slot");
    }

    #[test]
    fn chat_votes_count_once_per_user_and_the_last_one_wins() {
        let mut p = Polls::default();
        let s = p.reserve(&spec(&["a", "b", "c"])).unwrap();
        p.begin(
            s,
            vec![(Side::Twitch, chat()), (Side::Youtube, native("yt"))],
            0,
        )
        .unwrap();
        assert!(p.chat_vote(Side::Twitch, "u1", "1"));
        assert!(p.chat_vote(Side::Twitch, "u2", " 2 "));
        assert!(p.chat_vote(Side::Twitch, "u3", "#3"));
        assert!(!p.chat_vote(Side::Twitch, "u1", "1"), "the same vote again");
        assert!(p.chat_vote(Side::Twitch, "u1", "2"), "changed their mind");
        assert!(!p.chat_vote(Side::Twitch, "u4", "4"), "no option 4");
        assert!(
            !p.chat_vote(Side::Twitch, "u4", "2 please"),
            "not just a number"
        );
        assert!(!p.chat_vote(Side::Twitch, "u4", "0"));
        assert!(
            !p.chat_vote(Side::Youtube, "u5", "1"),
            "YouTube's poll is native: chat isn't a vote"
        );
        assert_eq!(p.current().unwrap().counts, vec![0, 2, 1]);
        assert_eq!(
            p.current().unwrap().to_close(),
            vec![(Side::Youtube, "yt".to_string())],
            "chat votes have nothing to close"
        );
        p.end(None, 9).unwrap();
        assert!(!p.chat_vote(Side::Twitch, "u6", "1"), "ended");
    }

    #[test]
    fn recent_keeps_the_last_few_newest_first() {
        let mut p = Polls::default();
        for i in 0..7u64 {
            let mut s = spec(&["a", "b"]);
            s.question = format!("q{i}");
            let s = p.reserve(&s).unwrap();
            p.begin(s, vec![(Side::Twitch, native("x"))], i).unwrap();
            p.end(None, i).unwrap();
        }
        let r: Vec<&str> = p.recent().iter().map(|p| p.question.as_str()).collect();
        assert_eq!(r, vec!["q6", "q5", "q4", "q3", "q2"]);
    }

    #[test]
    fn the_poll_serializes_without_platform_ids_or_voters() {
        let mut p = Polls::default();
        let s = p.reserve(&spec(&["a", "b"])).unwrap();
        p.begin(
            s,
            vec![(Side::Twitch, chat()), (Side::Youtube, native("secret-id"))],
            0,
        )
        .unwrap();
        p.chat_vote(Side::Twitch, "viewer-42", "1");
        let v = serde_json::to_value(p.current().unwrap()).unwrap();
        let text = v.to_string();
        assert!(!text.contains("secret-id") && !text.contains("viewer-42"));
        assert_eq!(v["state"], "open");
        assert_eq!(v["platforms"][0]["mode"], "chat");
        assert_eq!(v["platforms"][1]["platform"], "youtube");
    }
}
