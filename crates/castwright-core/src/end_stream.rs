// SPDX-License-Identifier: AGPL-3.0-or-later
//! The End stream sequence (#878): one action that runs the goodbye in order — outro scene,
//! credits, a raid, then the outputs and the recording stop.
//!
//! ```toml
//! [end_stream]
//! steps = [
//!   { scene = "ending", hold_s = 20 },                          # switch, then wait
//!   { scene = "credits", until = "credits-rest", max_s = 60 },  # until the roll rests, or the time runs out
//!   { raid = "ask", timeout_s = 60 },                           # the booth picks a target or skips
//!   "stop-outputs",
//!   "stop-recording",
//! ]
//! ```
//!
//! Rules:
//! - **No `[end_stream]`, no sequence.** End stream then stops the outputs and the recording,
//!   as going off air always has ([`default_steps`]).
//! - **A failed step is reported and the sequence carries on**, unless the step says
//!   `required = true`: then the sequence stops there, still live if the outputs hadn't
//!   stopped yet.
//! - **Cancel stops where it is.** Nothing further runs, so a cancel before `stop-outputs`
//!   leaves the stream live. A step already talking to something (a raid, the outputs
//!   stopping) finishes first; nothing after it runs. A raid Twitch has accepted but not sent
//!   yet is called off.
//! - **Skip ends the current step** and moves to the next. It can't interrupt a step that's
//!   talking to something.
//! - **`until = "credits-rest"`** sends the credits cue when the step starts and waits until a
//!   credits page reports that this roll came to rest (matched by the cue's `at_ms`), or
//!   `max_s` runs out (default [`DEFAULT_MAX_S`]): a page that never reports, loops, or isn't
//!   open costs `max_s`, never a stuck sequence.
//! - **`raid = "ask"`** waits for a target from the booth, or a skip; nobody answering in
//!   `timeout_s` (default [`DEFAULT_ASK_S`]) skips the raid.
//! - **A raid step lasts until the raid goes** (#898). Twitch only starts a 90 s countdown
//!   when it accepts one, so the step waits for Twitch to say the raid went
//!   ([`Run::raid_went`]), or [`RAID_GO_S`], before the outputs may stop.
//! - **The raid comes before the outputs stop**: a raid step after `stop-outputs` is a config
//!   problem.
//!
//! No clocks here: every call takes `now` in ms, so tests drive time by hand. [`Run`] decides
//! what happens next; whoever drives it ([`drive`], or the API's task) does the work and says
//! how it went.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::model::Id;

/// `max_s` for a credits-rest step that doesn't say.
pub const DEFAULT_MAX_S: u32 = 120;
/// How long `raid = "ask"` waits for a target unless `timeout_s` says otherwise.
pub const DEFAULT_ASK_S: u32 = 60;
/// How long a raid step waits for Twitch to say the raid went: its 90 s countdown, and some.
pub const RAID_GO_S: u32 = 100;
/// The longest any hold, `max_s` or `timeout_s` may be, in seconds.
pub const MAX_WAIT_S: u32 = 600;
/// What `until` may say.
pub const CREDITS_REST: &str = "credits-rest";
/// The step that stops every output (going off air).
pub const STOP_OUTPUTS: &str = "stop-outputs";
/// The step that stops the recording.
pub const STOP_RECORDING: &str = "stop-recording";

/// `[end_stream]` in the config.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EndStreamConfig {
    #[serde(default)]
    pub steps: Vec<RawStep>,
}

/// One step as written: a word (`"stop-outputs"`) or a table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RawStep {
    Word(String),
    Table(StepTable),
}

/// A step's table as written. Unknown keys are kept so they can be named as a problem.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StepTable {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scene: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_s: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_s: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_s: Option<u32>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub required: bool,
    #[serde(flatten)]
    pub extra: std::collections::BTreeMap<String, toml::Value>,
}

/// A checked step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub kind: Kind,
    /// A failure stops the sequence instead of moving on.
    pub required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// Switch program to `scene`, then wait.
    Scene {
        scene: Id,
        wait: SceneWait,
    },
    /// Wait.
    Hold {
        hold_s: u32,
    },
    /// Raid a channel on Twitch.
    Raid(RaidTarget),
    StopOutputs,
    StopRecording,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SceneWait {
    /// Move on right after the switch.
    None,
    Hold {
        hold_s: u32,
    },
    /// Roll the credits; move on once they rest, or after `max_s`.
    CreditsRest {
        max_s: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RaidTarget {
    /// The booth picks, or skips; nobody answering in `timeout_s` skips.
    Ask { timeout_s: u32 },
    /// This channel (a Twitch login, lowercased).
    Channel(String),
}

/// Whether `s` reads as a Twitch login: 1–25 letters, digits and underscores.
pub fn valid_login(s: &str) -> bool {
    (1..=25).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// A login from the booth or the config, cleaned up: trimmed, `@` and a twitch.tv URL
/// dropped, lowercased. `None` when it isn't one.
pub fn clean_login(s: &str) -> Option<String> {
    let s = s.trim();
    let s = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .unwrap_or(s);
    let s = s
        .strip_prefix("www.twitch.tv/")
        .or_else(|| s.strip_prefix("twitch.tv/"))
        .unwrap_or(s);
    let s = s.trim_start_matches('@').trim_end_matches('/');
    valid_login(s).then(|| s.to_ascii_lowercase())
}

fn wait_ok(what: &str, n: u32, problems: &mut Vec<String>, at: &str) {
    if n == 0 || n > MAX_WAIT_S {
        problems.push(format!(
            "end_stream step {at}: `{what}` must be 1–{MAX_WAIT_S} seconds, not {n}"
        ));
    }
}

impl RawStep {
    /// The checked step, or what's wrong with it. `index` is 1-based, for messages.
    fn check(&self, index: usize) -> Result<Step, Vec<String>> {
        let at = index.to_string();
        let mut p = Vec::new();
        let t = match self {
            RawStep::Word(w) => {
                return match w.as_str() {
                    STOP_OUTPUTS => Ok(Step {
                        kind: Kind::StopOutputs,
                        required: false,
                    }),
                    STOP_RECORDING => Ok(Step {
                        kind: Kind::StopRecording,
                        required: false,
                    }),
                    other => Err(vec![format!(
                        "end_stream step {at}: `{other}` isn't a step; a word step is `{STOP_OUTPUTS}` or `{STOP_RECORDING}`"
                    )]),
                };
            }
            RawStep::Table(t) => t,
        };
        for k in t.extra.keys() {
            p.push(format!(
                "end_stream step {at}: unknown key `{k}` (a step has scene, hold_s, until, max_s, raid, timeout_s, required)"
            ));
        }
        let kind = match (&t.scene, &t.raid) {
            (Some(_), Some(_)) => {
                p.push(format!(
                    "end_stream step {at}: a step is a scene or a raid, not both"
                ));
                None
            }
            (Some(scene), None) => {
                if t.timeout_s.is_some() {
                    p.push(format!(
                        "end_stream step {at}: `timeout_s` goes with `raid = \"ask\"`"
                    ));
                }
                let wait = match (&t.until, t.hold_s) {
                    (Some(_), Some(_)) => {
                        p.push(format!(
                            "end_stream step {at}: a scene step waits `hold_s` or `until`, not both"
                        ));
                        SceneWait::None
                    }
                    (Some(u), None) if u == CREDITS_REST => {
                        let max_s = t.max_s.unwrap_or(DEFAULT_MAX_S);
                        wait_ok("max_s", max_s, &mut p, &at);
                        SceneWait::CreditsRest { max_s }
                    }
                    (Some(u), None) => {
                        p.push(format!(
                            "end_stream step {at}: `until = \"{u}\"`: the only thing to wait for is `{CREDITS_REST}`"
                        ));
                        SceneWait::None
                    }
                    (None, h) => {
                        if t.max_s.is_some() {
                            p.push(format!(
                                "end_stream step {at}: `max_s` goes with `until = \"{CREDITS_REST}\"`"
                            ));
                        }
                        match h {
                            Some(hold_s) => {
                                wait_ok("hold_s", hold_s, &mut p, &at);
                                SceneWait::Hold { hold_s }
                            }
                            None => SceneWait::None,
                        }
                    }
                };
                Some(Kind::Scene {
                    scene: scene.clone(),
                    wait,
                })
            }
            (None, Some(raid)) => {
                for (k, set) in [
                    ("hold_s", t.hold_s.is_some()),
                    ("until", t.until.is_some()),
                    ("max_s", t.max_s.is_some()),
                ] {
                    if set {
                        p.push(format!(
                            "end_stream step {at}: a raid step doesn't take `{k}`; add a `hold_s` step around it"
                        ));
                    }
                }
                if raid == "ask" {
                    let timeout_s = t.timeout_s.unwrap_or(DEFAULT_ASK_S);
                    wait_ok("timeout_s", timeout_s, &mut p, &at);
                    Some(Kind::Raid(RaidTarget::Ask { timeout_s }))
                } else {
                    if t.timeout_s.is_some() {
                        p.push(format!(
                            "end_stream step {at}: `timeout_s` goes with `raid = \"ask\"`"
                        ));
                    }
                    match clean_login(raid) {
                        Some(login) => Some(Kind::Raid(RaidTarget::Channel(login))),
                        None => {
                            p.push(format!(
                                "end_stream step {at}: `raid = \"{raid}\"` is neither \"ask\" nor a Twitch channel name"
                            ));
                            None
                        }
                    }
                }
            }
            (None, None) => {
                for (k, set) in [
                    ("until", t.until.is_some()),
                    ("max_s", t.max_s.is_some()),
                    ("timeout_s", t.timeout_s.is_some()),
                ] {
                    if set {
                        p.push(format!(
                            "end_stream step {at}: `{k}` needs a `scene` or `raid` in the same step"
                        ));
                    }
                }
                match t.hold_s {
                    Some(hold_s) => {
                        wait_ok("hold_s", hold_s, &mut p, &at);
                        Some(Kind::Hold { hold_s })
                    }
                    None => {
                        p.push(format!(
                            "end_stream step {at}: a step needs a `scene`, a `raid` or a `hold_s`"
                        ));
                        None
                    }
                }
            }
        };
        match kind {
            Some(kind) if p.is_empty() => Ok(Step {
                kind,
                required: t.required,
            }),
            _ => Err(p),
        }
    }
}

impl EndStreamConfig {
    /// The checked steps, or every problem. `scenes`: the config's scene ids.
    pub fn plan(&self, scenes: &[&Id]) -> Result<Vec<Step>, Vec<String>> {
        let mut problems = Vec::new();
        let mut steps = Vec::new();
        if self.steps.is_empty() {
            problems.push(
                "end_stream has no steps; list them, or leave `[end_stream]` out to just stop the outputs and the recording".to_string(),
            );
        }
        for (i, raw) in self.steps.iter().enumerate() {
            match raw.check(i + 1) {
                Ok(s) => steps.push((i + 1, s)),
                Err(p) => problems.extend(p),
            }
        }
        let mut stopped_at = None;
        let mut seen_rec = false;
        for (i, s) in &steps {
            match &s.kind {
                Kind::Scene { scene, .. } if !scenes.contains(&scene) => problems.push(format!(
                    "end_stream step {i}: there's no scene `{scene}`"
                )),
                Kind::Raid(_) if stopped_at.is_some() => problems.push(format!(
                    "end_stream step {i}: the raid has to come before `{STOP_OUTPUTS}` (step {}): Twitch won't raid from a channel that's off air",
                    stopped_at.unwrap_or_default()
                )),
                Kind::StopOutputs if stopped_at.is_some() => problems.push(format!(
                    "end_stream step {i}: `{STOP_OUTPUTS}` is listed twice"
                )),
                Kind::StopOutputs => stopped_at = Some(*i),
                Kind::StopRecording if seen_rec => problems.push(format!(
                    "end_stream step {i}: `{STOP_RECORDING}` is listed twice"
                )),
                Kind::StopRecording => seen_rec = true,
                _ => {}
            }
        }
        if problems.is_empty() {
            Ok(steps.into_iter().map(|(_, s)| s).collect())
        } else {
            Err(problems)
        }
    }

    /// What's wrong with `[end_stream]`, for config validation.
    pub fn problems(&self, scenes: &[&Id]) -> Vec<String> {
        self.plan(scenes).err().unwrap_or_default()
    }
}

/// End stream without `[end_stream]`: the outputs, then the recording.
pub fn default_steps() -> Vec<Step> {
    vec![
        Step {
            kind: Kind::StopOutputs,
            required: false,
        },
        Step {
            kind: Kind::StopRecording,
            required: false,
        },
    ]
}

/// Something the driver does for the sequence. Each one blocks or awaits; the sequence
/// waits for [`Run::done`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Switch program to this scene.
    Scene(Id),
    /// Send the credits cue (`credits.roll`); the outcome's `roll_at` is the cue's `at_ms`.
    RollCredits,
    /// Start a Twitch raid to this login. Twitch counts down before it goes.
    Raid(String),
    /// Call off the raid Twitch is still counting down.
    CancelRaid,
    StopOutputs,
    StopRecording,
}

/// How an [`Effect`] went, when it went well.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outcome {
    /// The credits cue's `at_ms`, for [`Effect::RollCredits`].
    pub roll_at: Option<u64>,
    /// A word for the booth ("already off air").
    pub note: Option<String>,
}

impl Outcome {
    pub fn note(s: impl Into<String>) -> Self {
        Self {
            roll_at: None,
            note: Some(s.into()),
        }
    }
}

/// What the driver should do now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    /// Do this, then call [`Run::done`].
    Do(Effect),
    /// Nothing until this many ms pass, or a call (skip, a raid target, the credits resting)
    /// moves it on. `None`: only a call does (an effect is in flight).
    Wait(Option<u64>),
    /// The sequence is over.
    Idle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RunState {
    Running,
    /// Every step ran (some may have failed or been skipped).
    Done,
    Cancelled,
    /// A `required` step failed.
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum StepState {
    Pending,
    Running,
    Done,
    Skipped,
    Failed,
    Cancelled,
}

/// What a step is waiting for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Waiting {
    /// An effect is in flight (switching, raiding, stopping).
    Action,
    Hold,
    CreditsRest,
    RaidTarget,
    /// Twitch accepted the raid and is counting down.
    RaidGo,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Op {
    Do(Effect),
    Hold(u64),
    Rest(u64),
    Ask(u64),
    RaidGo(u64),
}

/// A raid Twitch has accepted, until it goes or its countdown must be over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingRaid {
    /// The step that started it.
    step: usize,
    until: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Ready,
    Busy,
    Waiting { until: u64, kind: Waiting },
}

/// One step's state, for the booth.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StepRun {
    state: StepState,
    message: Option<String>,
    /// The raid's target, once known.
    target: Option<String>,
}

/// Why a call on a [`Run`] was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RunError {
    #[error("End stream isn't running")]
    NotRunning,
    #[error("the step is busy ({0}); wait for it to finish")]
    Busy(String),
    #[error("End stream isn't asking for a raid target")]
    NotAsking,
    #[error("`{0}` isn't a Twitch channel name")]
    BadLogin(String),
}

/// A running (or finished) End stream sequence.
#[derive(Debug, Clone)]
pub struct Run {
    steps: Vec<Step>,
    runs: Vec<StepRun>,
    /// Whether the steps came from `[end_stream]` (else [`default_steps`]).
    configured: bool,
    /// How many ms a config second is (1000; tests run faster).
    second_ms: u64,
    index: usize,
    ops: Vec<Op>,
    op: usize,
    phase: Phase,
    state: RunState,
    started_ms: u64,
    ended_ms: Option<u64>,
    /// The current step's credits cue, to match a page's report against.
    roll_at: Option<u64>,
    /// A cancel that couldn't end the run at once: applied when the effect in flight is done
    /// and a pending raid is called off.
    cancel_asked: bool,
    raid: Option<PendingRaid>,
    /// [`Effect::CancelRaid`] is the effect in flight.
    calling_off: bool,
    /// Bumps on every change, so a driver knows when to announce.
    rev: u64,
}

impl Run {
    /// A sequence starting at `now`. `second_ms` is how long a config second is (1000).
    pub fn new(steps: Vec<Step>, configured: bool, now: u64, second_ms: u64) -> Self {
        let runs = steps
            .iter()
            .map(|_| StepRun {
                state: StepState::Pending,
                message: None,
                target: None,
            })
            .collect();
        let mut r = Self {
            steps,
            runs,
            configured,
            second_ms,
            index: 0,
            ops: Vec::new(),
            op: 0,
            phase: Phase::Ready,
            state: RunState::Running,
            started_ms: now,
            ended_ms: None,
            roll_at: None,
            cancel_asked: false,
            raid: None,
            calling_off: false,
            rev: 0,
        };
        r.enter(0);
        r
    }

    pub fn state(&self) -> RunState {
        self.state
    }

    pub fn running(&self) -> bool {
        self.state == RunState::Running
    }

    pub fn rev(&self) -> u64 {
        self.rev
    }

    fn s(&self, n: u32) -> u64 {
        u64::from(n) * self.second_ms
    }

    fn raid_go(&self) -> Op {
        Op::RaidGo(self.s(RAID_GO_S))
    }

    /// Load step `i`'s ops.
    fn enter(&mut self, i: usize) {
        self.index = i;
        self.op = 0;
        self.roll_at = None;
        self.phase = Phase::Ready;
        self.ops = match self.steps.get(i).map(|s| s.kind.clone()) {
            None => Vec::new(),
            Some(Kind::Scene { scene, wait }) => {
                let mut ops = vec![Op::Do(Effect::Scene(scene))];
                match wait {
                    SceneWait::None => {}
                    SceneWait::Hold { hold_s } => ops.push(Op::Hold(self.s(hold_s))),
                    SceneWait::CreditsRest { max_s } => {
                        ops.push(Op::Do(Effect::RollCredits));
                        ops.push(Op::Rest(self.s(max_s)));
                    }
                }
                ops
            }
            Some(Kind::Hold { hold_s }) => vec![Op::Hold(self.s(hold_s))],
            Some(Kind::Raid(RaidTarget::Ask { timeout_s })) => vec![Op::Ask(self.s(timeout_s))],
            Some(Kind::Raid(RaidTarget::Channel(login))) => {
                if let Some(r) = self.runs.get_mut(i) {
                    r.target = Some(login.clone());
                }
                vec![Op::Do(Effect::Raid(login)), self.raid_go()]
            }
            Some(Kind::StopOutputs) => vec![Op::Do(Effect::StopOutputs)],
            Some(Kind::StopRecording) => vec![Op::Do(Effect::StopRecording)],
        };
        if let Some(r) = self.runs.get_mut(i) {
            r.state = StepState::Running;
        }
    }

    /// Close the current step as `state` and move to the next.
    fn close(&mut self, state: StepState, message: Option<String>) {
        if let Some(r) = self.runs.get_mut(self.index) {
            r.state = state;
            if message.is_some() {
                r.message = message;
            }
        }
        self.rev += 1;
        self.enter(self.index + 1);
    }

    fn finish(&mut self, state: RunState, now: u64) {
        self.state = state;
        self.ended_ms = Some(now);
        self.phase = Phase::Ready;
        self.rev += 1;
    }

    fn note(&mut self, note: Option<String>) {
        if let (Some(n), Some(r)) = (note, self.runs.get_mut(self.index)) {
            r.message = Some(n);
        }
    }

    /// What to do now. Moves past waits that ran out.
    pub fn next(&mut self, now: u64) -> Next {
        loop {
            if self.state != RunState::Running {
                return Next::Idle;
            }
            match self.phase {
                Phase::Busy => return Next::Wait(None),
                Phase::Waiting { until, kind } => {
                    if now < until {
                        return Next::Wait(Some(until - now));
                    }
                    match kind {
                        Waiting::RaidTarget => self.close(
                            StepState::Skipped,
                            Some("nobody picked a raid target in time".into()),
                        ),
                        Waiting::RaidGo => {
                            self.raid = None;
                            self.close(
                                StepState::Done,
                                Some("Twitch took the raid but never said it went".into()),
                            );
                        }
                        Waiting::CreditsRest => {
                            self.note(Some("max_s ran out before the credits came to rest".into()));
                            self.op += 1;
                            self.phase = Phase::Ready;
                            self.rev += 1;
                        }
                        _ => {
                            self.op += 1;
                            self.phase = Phase::Ready;
                            self.rev += 1;
                        }
                    }
                }
                Phase::Ready if self.cancel_asked => {
                    if !self.raid_pending(now) {
                        self.finish(RunState::Cancelled, now);
                        return Next::Idle;
                    }
                    self.calling_off = true;
                    self.phase = Phase::Busy;
                    self.rev += 1;
                    return Next::Do(Effect::CancelRaid);
                }
                Phase::Ready => {
                    if self.index >= self.steps.len() {
                        self.finish(RunState::Done, now);
                        return Next::Idle;
                    }
                    let Some(op) = self.ops.get(self.op).cloned() else {
                        self.close(StepState::Done, None);
                        continue;
                    };
                    self.rev += 1;
                    match op {
                        Op::Do(e) => {
                            self.phase = Phase::Busy;
                            return Next::Do(e);
                        }
                        Op::Hold(ms) => {
                            self.phase = Phase::Waiting {
                                until: now + ms,
                                kind: Waiting::Hold,
                            }
                        }
                        Op::Rest(ms) => {
                            self.phase = Phase::Waiting {
                                until: now + ms,
                                kind: Waiting::CreditsRest,
                            }
                        }
                        Op::Ask(ms) => {
                            self.phase = Phase::Waiting {
                                until: now + ms,
                                kind: Waiting::RaidTarget,
                            }
                        }
                        Op::RaidGo(ms) => {
                            self.phase = Phase::Waiting {
                                until: now + ms,
                                kind: Waiting::RaidGo,
                            }
                        }
                    }
                }
            }
        }
    }

    /// How the effect [`Self::next`] handed out went.
    pub fn done(&mut self, result: Result<Outcome, String>, now: u64) {
        if self.phase != Phase::Busy {
            return;
        }
        self.phase = Phase::Ready;
        self.rev += 1;
        if std::mem::take(&mut self.calling_off) {
            self.called_off(result, now);
            return;
        }
        match result {
            Ok(o) => {
                if let Some(Op::Do(Effect::Raid(_))) = self.ops.get(self.op) {
                    self.raid = Some(PendingRaid {
                        step: self.index,
                        until: now + self.s(RAID_GO_S),
                    });
                }
                if o.roll_at.is_some() {
                    self.roll_at = o.roll_at;
                }
                self.note(o.note);
                self.op += 1;
                if self.cancel_asked {
                    // What's done is done; nothing after it runs.
                    if self.op >= self.ops.len()
                        && let Some(r) = self.runs.get_mut(self.index)
                    {
                        r.state = StepState::Done;
                    } else if let Some(r) = self.runs.get_mut(self.index) {
                        r.state = StepState::Cancelled;
                    }
                    self.end_cancelled(now);
                }
            }
            Err(e) => {
                let required = self.steps.get(self.index).is_some_and(|s| s.required);
                if let Some(r) = self.runs.get_mut(self.index) {
                    r.state = StepState::Failed;
                    r.message = Some(e);
                }
                if required {
                    self.finish(RunState::Failed, now);
                } else if self.cancel_asked {
                    self.end_cancelled(now);
                } else {
                    self.enter(self.index + 1);
                }
            }
        }
    }

    /// Whether Twitch is still counting a raid down.
    fn raid_pending(&self, now: u64) -> bool {
        self.raid.is_some_and(|r| now < r.until)
    }

    /// End a cancelled run, unless there's a raid to call off first ([`Self::next`] does).
    fn end_cancelled(&mut self, now: u64) {
        if !self.raid_pending(now) {
            self.finish(RunState::Cancelled, now);
        }
    }

    /// How calling the raid off went: onto the raid's own step, and the run is over.
    fn called_off(&mut self, result: Result<Outcome, String>, now: u64) {
        // Gone meanwhile: Twitch said so before it answered this.
        if let Some(raid) = self.raid.take()
            && let Some(r) = self.runs.get_mut(raid.step)
        {
            (r.state, r.message) = match result {
                Ok(_) => (StepState::Cancelled, Some("the raid was called off".into())),
                Err(e) => (
                    StepState::Failed,
                    Some(format!(
                        "couldn't call the raid off, so cancel it in your Twitch chat: {e}"
                    )),
                ),
            };
        }
        self.finish(RunState::Cancelled, now);
    }

    fn busy(&self) -> Option<RunError> {
        if self.cancel_asked {
            return Some(RunError::Busy("cancelling".into()));
        }
        (self.phase == Phase::Busy).then(|| {
            RunError::Busy(
                self.ops
                    .get(self.op)
                    .map(|op| match op {
                        Op::Do(Effect::Scene(s)) => format!("switching to `{s}`"),
                        Op::Do(Effect::RollCredits) => "rolling the credits".into(),
                        Op::Do(Effect::Raid(l)) => format!("asking Twitch to raid {l}"),
                        Op::Do(Effect::StopOutputs) => "stopping the outputs".into(),
                        Op::Do(Effect::StopRecording) => "stopping the recording".into(),
                        _ => "working".into(),
                    })
                    .unwrap_or_default(),
            )
        })
    }

    /// End the current step now and move on.
    pub fn skip(&mut self, _now: u64) -> Result<(), RunError> {
        if !self.running() {
            return Err(RunError::NotRunning);
        }
        if let Some(e) = self.busy() {
            return Err(e);
        }
        if matches!(
            self.phase,
            Phase::Waiting {
                kind: Waiting::RaidGo,
                ..
            }
        ) {
            // Moving on isn't calling it off: Twitch still has the raid.
            self.close(
                StepState::Done,
                Some("moved on before the raid went".into()),
            );
        } else {
            self.close(StepState::Skipped, Some("skipped".into()));
        }
        Ok(())
    }

    /// Stop here: nothing further runs. An effect in flight finishes first, and a raid Twitch
    /// is still counting down is called off. Returns whether the sequence is over now (else it
    /// ends when that's done).
    pub fn cancel(&mut self, now: u64) -> Result<bool, RunError> {
        if !self.running() {
            return Err(RunError::NotRunning);
        }
        if self.phase == Phase::Busy {
            self.cancel_asked = true;
            self.rev += 1;
            return Ok(false);
        }
        if let Some(r) = self.runs.get_mut(self.index) {
            r.state = StepState::Cancelled;
        }
        if self.raid_pending(now) {
            self.cancel_asked = true;
            self.phase = Phase::Ready;
            self.rev += 1;
            return Ok(false);
        }
        self.finish(RunState::Cancelled, now);
        Ok(true)
    }

    /// The booth's answer to `raid = "ask"`: raid `login` next.
    pub fn raid_target(&mut self, login: &str, _now: u64) -> Result<String, RunError> {
        if !self.running() {
            return Err(RunError::NotRunning);
        }
        let Phase::Waiting {
            kind: Waiting::RaidTarget,
            ..
        } = self.phase
        else {
            return Err(RunError::NotAsking);
        };
        let login = clean_login(login).ok_or_else(|| RunError::BadLogin(login.to_string()))?;
        self.ops.push(Op::Do(Effect::Raid(login.clone())));
        self.ops.push(self.raid_go());
        self.op += 1;
        self.phase = Phase::Ready;
        if let Some(r) = self.runs.get_mut(self.index) {
            r.target = Some(login.clone());
        }
        self.rev += 1;
        Ok(login)
    }

    /// The booth's skip of `raid = "ask"`. Only while asking, so a late skip can't end the
    /// step after it.
    pub fn raid_skip(&mut self, now: u64) -> Result<(), RunError> {
        if !self.running() {
            return Err(RunError::NotRunning);
        }
        if !matches!(
            self.phase,
            Phase::Waiting {
                kind: Waiting::RaidTarget,
                ..
            }
        ) {
            return Err(RunError::NotAsking);
        }
        self.skip(now)
    }

    /// Twitch says a raid from this channel to `login` went. Returns whether it was this
    /// sequence's; if its step was waiting for that, the sequence moves on.
    pub fn raid_went(&mut self, login: &str, _now: u64) -> bool {
        let Some(raid) = self.raid else { return false };
        let ours = self
            .runs
            .get(raid.step)
            .and_then(|r| r.target.as_deref())
            .is_some_and(|t| t.eq_ignore_ascii_case(login));
        if !self.running() || !ours {
            return false;
        }
        self.raid = None;
        let note = Some(format!("raided {}", login.to_ascii_lowercase()));
        let waiting = matches!(
            self.phase,
            Phase::Waiting {
                kind: Waiting::RaidGo,
                ..
            }
        );
        if waiting {
            self.close(StepState::Done, note);
        } else if let Some(r) = self.runs.get_mut(raid.step) {
            // Skipped past, or cancelled just as it went.
            r.state = StepState::Done;
            r.message = note;
            self.rev += 1;
        }
        true
    }

    /// A credits page says the roll cued at `roll_at` came to rest. Returns whether it moved
    /// the sequence on (only the current step's own roll does).
    pub fn credits_rested(&mut self, roll_at: u64, _now: u64) -> bool {
        let waiting = matches!(
            self.phase,
            Phase::Waiting {
                kind: Waiting::CreditsRest,
                ..
            }
        );
        if !self.running() || !waiting || self.roll_at != Some(roll_at) {
            return false;
        }
        self.note(Some("the credits came to rest".into()));
        self.op += 1;
        self.phase = Phase::Ready;
        self.rev += 1;
        true
    }

    /// For the booth: the whole sequence, where it is and how long the wait has left.
    pub fn view(&self, now: u64) -> Value {
        let (waiting, until) = match self.phase {
            _ if !self.running() => (None, None),
            Phase::Busy => (Some(Waiting::Action), None),
            Phase::Waiting { until, kind } => (Some(kind), Some(until)),
            Phase::Ready => (None, None),
        };
        let steps: Vec<Value> = self
            .steps
            .iter()
            .zip(&self.runs)
            .map(|(s, r)| {
                let mut v = step_json(s);
                v["state"] = json!(r.state);
                if let Some(m) = &r.message {
                    v["message"] = json!(m);
                }
                if let Some(t) = &r.target {
                    v["target"] = json!(t);
                }
                v
            })
            .collect();
        json!({
            "state": self.state,
            "configured": self.configured,
            "step": self.running().then_some(self.index),
            "waiting": waiting,
            "until_ms": until,
            "remaining_ms": until.map(|u| u.saturating_sub(now)),
            "cancelling": self.cancel_asked && self.running(),
            "started_ms": self.started_ms,
            "ended_ms": self.ended_ms,
            "steps": steps,
        })
    }
}

/// A step as the booth lists it.
pub fn step_json(s: &Step) -> Value {
    let mut v = match &s.kind {
        Kind::Scene { scene, wait } => {
            let mut v = json!({ "kind": "scene", "scene": scene });
            match wait {
                SceneWait::None => {}
                SceneWait::Hold { hold_s } => v["hold_s"] = json!(hold_s),
                SceneWait::CreditsRest { max_s } => {
                    v["until"] = json!(CREDITS_REST);
                    v["max_s"] = json!(max_s);
                }
            }
            v
        }
        Kind::Hold { hold_s } => json!({ "kind": "hold", "hold_s": hold_s }),
        Kind::Raid(RaidTarget::Ask { timeout_s }) => {
            json!({ "kind": "raid", "raid": "ask", "timeout_s": timeout_s })
        }
        Kind::Raid(RaidTarget::Channel(l)) => json!({ "kind": "raid", "raid": l }),
        Kind::StopOutputs => json!({ "kind": STOP_OUTPUTS }),
        Kind::StopRecording => json!({ "kind": STOP_RECORDING }),
    };
    v["required"] = json!(s.required);
    v
}

/// Does the effects for a sequence.
pub trait Effects {
    fn run(&mut self, effect: &Effect) -> Result<Outcome, String>;
}

/// Runs `run` at `now` until it waits or ends: each effect is done through `fx` on the spot.
/// The API drives it the same way, with the effects awaited outside the lock.
pub fn drive(run: &mut Run, now: u64, fx: &mut dyn Effects) -> Next {
    loop {
        match run.next(now) {
            Next::Do(e) => {
                let r = fx.run(&e);
                run.done(r, now);
            }
            other => return other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(toml_text: &str) -> EndStreamConfig {
        #[derive(Deserialize)]
        struct W {
            end_stream: EndStreamConfig,
        }
        toml::from_str::<W>(toml_text).unwrap().end_stream
    }

    fn ids(names: &[&str]) -> Vec<Id> {
        names.iter().map(|n| Id::new(*n)).collect()
    }

    const ISSUE: &str = r#"
        [end_stream]
        steps = [
          { scene = "ending", hold_s = 20 },
          { scene = "credits", until = "credits-rest", max_s = 60 },
          { raid = "ask" },
          { hold_s = 10 },
          "stop-outputs",
          "stop-recording",
        ]
    "#;

    fn plan(text: &str) -> Result<Vec<Step>, Vec<String>> {
        let scenes = ids(&["ending", "credits", "live"]);
        let refs: Vec<&Id> = scenes.iter().collect();
        parse(text).plan(&refs)
    }

    #[test]
    fn the_issue_s_example_parses() {
        let steps = plan(ISSUE).unwrap();
        assert_eq!(
            steps.iter().map(|s| s.kind.clone()).collect::<Vec<_>>(),
            vec![
                Kind::Scene {
                    scene: Id::new("ending"),
                    wait: SceneWait::Hold { hold_s: 20 }
                },
                Kind::Scene {
                    scene: Id::new("credits"),
                    wait: SceneWait::CreditsRest { max_s: 60 }
                },
                Kind::Raid(RaidTarget::Ask {
                    timeout_s: DEFAULT_ASK_S
                }),
                Kind::Hold { hold_s: 10 },
                Kind::StopOutputs,
                Kind::StopRecording,
            ]
        );
        assert!(steps.iter().all(|s| !s.required));
    }

    #[test]
    fn it_round_trips_through_toml() {
        let c = parse(ISSUE);
        #[derive(Serialize, Deserialize)]
        struct W {
            end_stream: EndStreamConfig,
        }
        let text = toml::to_string(&W {
            end_stream: c.clone(),
        })
        .unwrap();
        assert_eq!(toml::from_str::<W>(&text).unwrap().end_stream, c, "{text}");
    }

    #[test]
    fn steps_take_a_fixed_raid_required_and_defaults() {
        let steps = plan(
            r#"[end_stream]
            steps = [{ scene = "credits", until = "credits-rest" },
                     { raid = "@SomeFriend", required = true },
                     { raid = "ask", timeout_s = 30 }, "stop-outputs"]"#,
        )
        .unwrap();
        assert_eq!(
            steps[0].kind,
            Kind::Scene {
                scene: Id::new("credits"),
                wait: SceneWait::CreditsRest {
                    max_s: DEFAULT_MAX_S
                }
            }
        );
        assert_eq!(
            steps[1],
            Step {
                kind: Kind::Raid(RaidTarget::Channel("somefriend".into())),
                required: true
            }
        );
        assert_eq!(steps[2].kind, Kind::Raid(RaidTarget::Ask { timeout_s: 30 }));
    }

    #[test]
    fn bad_steps_are_each_named() {
        for (text, want) in [
            (r#"steps = ["stop-everything"]"#, "isn't a step"),
            (
                r#"steps = [{ scene = "nope", hold_s = 5 }]"#,
                "no scene `nope`",
            ),
            (r#"steps = [{ scene = "live", raid = "ask" }]"#, "not both"),
            (
                r#"steps = [{ scene = "live", hold_s = 5, until = "credits-rest" }]"#,
                "not both",
            ),
            (
                r#"steps = [{ scene = "live", until = "dawn" }]"#,
                "credits-rest",
            ),
            (
                r#"steps = [{ scene = "live", max_s = 5 }]"#,
                "`max_s` goes with",
            ),
            (r#"steps = [{ scene = "live", hold_s = 0 }]"#, "1–600"),
            (r#"steps = [{ hold_s = 601 }]"#, "1–600"),
            (r#"steps = [{ raid = "not a login!" }]"#, "neither"),
            (
                r#"steps = [{ raid = "ask", hold_s = 5 }]"#,
                "doesn't take `hold_s`",
            ),
            (
                r#"steps = [{ raid = "pal", timeout_s = 5 }]"#,
                "goes with `raid",
            ),
            (r#"steps = [{ required = true }]"#, "needs a `scene`"),
            (
                r#"steps = [{ hold_s = 5, colour = "red" }]"#,
                "unknown key `colour`",
            ),
            (
                r#"steps = ["stop-outputs", { raid = "ask" }]"#,
                "before `stop-outputs`",
            ),
            (
                r#"steps = ["stop-outputs", "stop-outputs"]"#,
                "listed twice",
            ),
            (r#"steps = []"#, "no steps"),
        ] {
            let e = plan(&format!("[end_stream]\n{text}")).unwrap_err();
            assert!(e.iter().any(|p| p.contains(want)), "{text}: {e:?}");
        }
    }

    #[test]
    fn the_config_checks_end_stream_against_its_scenes() {
        let base = "schema_version = 1\n[[scene]]\nid = \"ending\"\nname = \"Ending\"\n";
        let ok = crate::Config::from_toml(&format!(
            "{base}[end_stream]\nsteps = [{{ scene = \"ending\", hold_s = 5 }}, \"stop-outputs\"]\n"
        ))
        .unwrap();
        assert_eq!(ok.end_stream.unwrap().steps.len(), 2);
        let e = crate::Config::from_toml(&format!(
            "{base}[end_stream]\nsteps = [{{ scene = \"credits\", hold_s = 5 }}]\n"
        ))
        .unwrap_err()
        .to_string();
        assert!(e.contains("no scene `credits`"), "{e}");
        assert!(crate::Config::from_toml(base).unwrap().end_stream.is_none());
    }

    #[test]
    fn logins_are_cleaned_up() {
        assert_eq!(clean_login(" @Pal_42 ").as_deref(), Some("pal_42"));
        assert_eq!(
            clean_login("https://www.twitch.tv/somefriend/").as_deref(),
            Some("somefriend")
        );
        assert_eq!(clean_login("two words"), None);
        assert_eq!(clean_login(""), None);
        assert_eq!(clean_login(&"a".repeat(26)), None);
    }

    /// Effects as the test wants them, and what was asked.
    #[derive(Default)]
    struct Fake {
        did: Vec<Effect>,
        fail: Vec<Effect>,
        roll_at: u64,
    }

    impl Effects for Fake {
        fn run(&mut self, e: &Effect) -> Result<Outcome, String> {
            self.did.push(e.clone());
            if self.fail.contains(e) {
                return Err(format!("{e:?} failed"));
            }
            Ok(match e {
                Effect::RollCredits => Outcome {
                    roll_at: Some(self.roll_at),
                    note: None,
                },
                _ => Outcome::default(),
            })
        }
    }

    fn states(r: &Run) -> Vec<String> {
        r.view(0)["steps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["state"].as_str().unwrap().to_string())
            .collect()
    }

    fn run_of(text: &str) -> Run {
        Run::new(plan(text).unwrap(), true, 0, 1000)
    }

    #[test]
    fn holds_wait_their_time_then_move_on() {
        let mut r = run_of(ISSUE);
        let mut fx = Fake {
            roll_at: 777,
            ..Default::default()
        };
        assert_eq!(drive(&mut r, 0, &mut fx), Next::Wait(Some(20_000)));
        assert_eq!(fx.did, vec![Effect::Scene(Id::new("ending"))]);
        let v = r.view(5_000);
        assert_eq!(v["step"], 0);
        assert_eq!(v["waiting"], "hold");
        assert_eq!(v["remaining_ms"], 15_000);
        // Not yet.
        assert_eq!(drive(&mut r, 19_999, &mut fx), Next::Wait(Some(1)));
        // The hold ends: the credits scene, the cue, then the wait for the roll to rest.
        assert_eq!(drive(&mut r, 20_000, &mut fx), Next::Wait(Some(60_000)));
        assert_eq!(
            fx.did[1..],
            [Effect::Scene(Id::new("credits")), Effect::RollCredits]
        );
        assert_eq!(r.view(20_000)["waiting"], "credits-rest");
        assert_eq!(states(&r)[..2], ["done", "running"]);
    }

    #[test]
    fn the_credits_resting_moves_on_but_only_for_this_roll() {
        let mut r = run_of(ISSUE);
        let mut fx = Fake {
            roll_at: 777,
            ..Default::default()
        };
        drive(&mut r, 0, &mut fx);
        drive(&mut r, 20_000, &mut fx);
        // A page resting from some older roll changes nothing.
        assert!(!r.credits_rested(111, 25_000));
        assert_eq!(r.view(25_000)["waiting"], "credits-rest");
        assert!(r.credits_rested(777, 31_000));
        // Next: asking for a raid target.
        assert_eq!(drive(&mut r, 31_000, &mut fx), Next::Wait(Some(60_000)));
        let v = r.view(31_000);
        assert_eq!(v["waiting"], "raid-target");
        assert_eq!(v["steps"][1]["message"], "the credits came to rest");
        assert!(!r.credits_rested(777, 31_000), "once only");
    }

    #[test]
    fn max_s_caps_the_credits_wait() {
        let mut r = run_of(ISSUE);
        let mut fx = Fake::default();
        drive(&mut r, 0, &mut fx);
        drive(&mut r, 20_000, &mut fx);
        assert_eq!(drive(&mut r, 80_000, &mut fx), Next::Wait(Some(60_000)));
        let v = r.view(80_000);
        assert_eq!(v["step"], 2);
        assert_eq!(v["steps"][1]["state"], "done");
        assert!(
            v["steps"][1]["message"]
                .as_str()
                .unwrap()
                .contains("max_s ran out")
        );
    }

    #[test]
    fn skip_ends_the_step_and_cancel_mid_hold_stops_everything() {
        let mut r = run_of(ISSUE);
        let mut fx = Fake::default();
        drive(&mut r, 0, &mut fx);
        r.skip(1_000).unwrap();
        assert_eq!(states(&r)[0], "skipped");
        drive(&mut r, 1_000, &mut fx);
        assert_eq!(r.view(1_000)["waiting"], "credits-rest");
        r.skip(2_000).unwrap();
        drive(&mut r, 2_000, &mut fx);
        r.raid_skip(2_500).unwrap();
        assert_eq!(drive(&mut r, 2_500, &mut fx), Next::Wait(Some(10_000)));
        assert_eq!(r.view(2_500)["steps"][3]["state"], "running");
        // Cancel mid-hold: nothing further, the outputs never stop.
        assert!(r.cancel(3_000).unwrap());
        assert_eq!(drive(&mut r, 60_000, &mut fx), Next::Idle);
        assert_eq!(r.state(), RunState::Cancelled);
        assert!(!fx.did.contains(&Effect::StopOutputs));
        assert_eq!(
            states(&r),
            [
                "skipped",
                "skipped",
                "skipped",
                "cancelled",
                "pending",
                "pending"
            ]
        );
        assert_eq!(r.view(3_000)["ended_ms"], 3_000);
        assert_eq!(r.skip(3_000), Err(RunError::NotRunning));
    }

    #[test]
    fn a_failing_step_is_reported_and_the_sequence_carries_on() {
        let mut r = run_of(
            r#"[end_stream]
            steps = [{ raid = "pal" }, "stop-outputs", "stop-recording"]"#,
        );
        let mut fx = Fake {
            fail: vec![Effect::Raid("pal".into())],
            ..Default::default()
        };
        assert_eq!(drive(&mut r, 0, &mut fx), Next::Idle);
        assert_eq!(r.state(), RunState::Done);
        assert_eq!(states(&r), ["failed", "done", "done"]);
        assert!(
            r.view(0)["steps"][0]["message"]
                .as_str()
                .unwrap()
                .contains("failed")
        );
        assert_eq!(
            fx.did,
            vec![
                Effect::Raid("pal".into()),
                Effect::StopOutputs,
                Effect::StopRecording
            ]
        );
    }

    #[test]
    fn a_required_step_that_fails_stops_the_sequence() {
        let mut r = run_of(
            r#"[end_stream]
            steps = [{ raid = "pal", required = true }, "stop-outputs"]"#,
        );
        let mut fx = Fake {
            fail: vec![Effect::Raid("pal".into())],
            ..Default::default()
        };
        assert_eq!(drive(&mut r, 0, &mut fx), Next::Idle);
        assert_eq!(r.state(), RunState::Failed);
        assert_eq!(states(&r), ["failed", "pending"]);
        assert!(!fx.did.contains(&Effect::StopOutputs), "still live");
    }

    #[test]
    fn ask_waits_for_a_target_then_raids_it() {
        let mut r = run_of(
            r#"[end_stream]
            steps = [{ raid = "ask", timeout_s = 30 }, "stop-outputs"]"#,
        );
        let mut fx = Fake::default();
        assert_eq!(drive(&mut r, 0, &mut fx), Next::Wait(Some(30_000)));
        assert_eq!(
            r.raid_target("bad login", 1_000),
            Err(RunError::BadLogin("bad login".into()))
        );
        assert_eq!(r.raid_target("@Pal", 1_000).unwrap(), "pal");
        assert_eq!(r.view(1_000)["steps"][0]["target"], "pal");
        assert_eq!(drive(&mut r, 1_000, &mut fx), Next::Wait(Some(100_000)));
        assert_eq!(r.view(1_000)["waiting"], "raid-go");
        assert!(r.raid_went("PAL", 91_000));
        assert_eq!(drive(&mut r, 91_000, &mut fx), Next::Idle);
        assert_eq!(
            fx.did,
            vec![Effect::Raid("pal".into()), Effect::StopOutputs]
        );
        assert_eq!(r.view(91_000)["steps"][0]["message"], "raided pal");
        assert_eq!(states(&r), ["done", "done"]);
        assert_eq!(r.raid_target("pal", 2_000), Err(RunError::NotRunning));
    }

    #[test]
    fn ask_skipped_or_unanswered_moves_on_without_raiding() {
        for skip in [true, false] {
            let mut r = run_of(
                r#"[end_stream]
                steps = [{ raid = "ask", timeout_s = 30 }, "stop-outputs"]"#,
            );
            let mut fx = Fake::default();
            drive(&mut r, 0, &mut fx);
            let at = if skip {
                r.raid_skip(5_000).unwrap();
                5_000
            } else {
                assert_eq!(drive(&mut r, 29_999, &mut fx), Next::Wait(Some(1)));
                30_000
            };
            assert_eq!(drive(&mut r, at, &mut fx), Next::Idle);
            assert_eq!(fx.did, vec![Effect::StopOutputs], "skip: {skip}");
            assert_eq!(states(&r), ["skipped", "done"]);
            let msg = r.view(at)["steps"][0]["message"].clone();
            assert_eq!(msg == "skipped", skip, "{msg}");
        }
    }

    #[test]
    fn a_raid_target_or_skip_is_refused_when_not_asking() {
        let mut r = run_of(ISSUE);
        drive(&mut r, 0, &mut Fake::default());
        assert_eq!(r.raid_target("pal", 0), Err(RunError::NotAsking));
        assert_eq!(r.raid_skip(0), Err(RunError::NotAsking));
    }

    #[test]
    fn cancel_while_an_effect_runs_waits_for_it_then_stops() {
        let mut r = run_of(
            r#"[end_stream]
            steps = [{ raid = "pal" }, "stop-outputs"]"#,
        );
        assert_eq!(r.next(0), Next::Do(Effect::Raid("pal".into())));
        assert!(matches!(r.skip(0), Err(RunError::Busy(m)) if m.contains("raid pal")));
        assert!(!r.cancel(0).unwrap());
        assert_eq!(r.view(0)["cancelling"], true);
        // Twitch took it after all, so it's called off before the run ends.
        r.done(Ok(Outcome::default()), 10);
        assert_eq!(r.next(10), Next::Do(Effect::CancelRaid));
        r.done(Ok(Outcome::default()), 20);
        assert_eq!(r.next(20), Next::Idle);
        assert_eq!(r.state(), RunState::Cancelled);
        assert_eq!(states(&r), ["cancelled", "pending"]);
        // A raid Twitch refused leaves nothing to call off.
        let mut r = run_of(RAID);
        r.next(0);
        r.cancel(0).unwrap();
        r.done(Err("no".into()), 10);
        assert_eq!(r.next(10), Next::Idle);
        assert_eq!(states(&r), ["failed", "pending", "pending"]);
    }

    const RAID: &str = r#"[end_stream]
        steps = [{ raid = "pal" }, { hold_s = 30 }, "stop-outputs"]"#;

    #[test]
    fn a_raid_twitch_never_confirms_moves_on_after_the_cap() {
        let mut r = run_of(RAID);
        let mut fx = Fake::default();
        assert_eq!(drive(&mut r, 0, &mut fx), Next::Wait(Some(100_000)));
        assert!(!r.raid_went("someoneelse", 50_000));
        assert_eq!(drive(&mut r, 99_999, &mut fx), Next::Wait(Some(1)));
        assert_eq!(drive(&mut r, 100_000, &mut fx), Next::Wait(Some(30_000)));
        assert_eq!(states(&r), ["done", "running", "pending"]);
        // Its countdown is long over: a cancel now has nothing to call off.
        assert!(r.cancel(101_000).unwrap());
        assert_eq!(fx.did, vec![Effect::Raid("pal".into())]);
    }

    #[test]
    fn cancelling_a_counting_down_raid_calls_it_off() {
        let mut r = run_of(RAID);
        let mut fx = Fake::default();
        drive(&mut r, 0, &mut fx);
        assert!(!r.cancel(5_000).unwrap());
        assert!(matches!(r.skip(5_000), Err(RunError::Busy(_))));
        assert_eq!(drive(&mut r, 5_000, &mut fx), Next::Idle);
        assert_eq!(fx.did, vec![Effect::Raid("pal".into()), Effect::CancelRaid]);
        assert_eq!(states(&r), ["cancelled", "pending", "pending"]);
        assert_eq!(r.state(), RunState::Cancelled);

        // Twitch won't: the step says to do it by hand, and the run still ends.
        let mut r = run_of(RAID);
        let mut fx = Fake {
            fail: vec![Effect::CancelRaid],
            ..Default::default()
        };
        drive(&mut r, 0, &mut fx);
        r.cancel(5_000).unwrap();
        assert_eq!(drive(&mut r, 5_000, &mut fx), Next::Idle);
        assert_eq!(states(&r), ["failed", "pending", "pending"]);
        assert_eq!(r.state(), RunState::Cancelled);
        let m = r.view(5_000)["steps"][0]["message"].to_string();
        assert!(m.contains("Twitch chat"), "{m}");
    }

    #[test]
    fn a_raid_that_goes_while_its_being_called_off_says_so() {
        let mut r = run_of(RAID);
        drive(&mut r, 0, &mut Fake::default());
        r.cancel(5_000).unwrap();
        assert_eq!(r.next(5_000), Next::Do(Effect::CancelRaid));
        assert!(r.raid_went("pal", 5_100));
        r.done(Err("no pending raid".into()), 5_200);
        assert_eq!(r.next(5_200), Next::Idle);
        assert_eq!(states(&r), ["done", "pending", "pending"]);
        assert_eq!(r.view(5_200)["steps"][0]["message"], "raided pal");
    }

    #[test]
    fn skipping_the_countdown_leaves_the_raid_going_until_a_cancel() {
        let mut r = run_of(RAID);
        let mut fx = Fake::default();
        drive(&mut r, 0, &mut fx);
        r.skip(5_000).unwrap();
        assert_eq!(drive(&mut r, 5_000, &mut fx), Next::Wait(Some(30_000)));
        assert_eq!(states(&r), ["done", "running", "pending"]);
        let mut gone = r.clone();
        // Still counting down during the hold, so a cancel calls it off.
        r.cancel(10_000).unwrap();
        assert_eq!(drive(&mut r, 10_000, &mut fx), Next::Idle);
        assert_eq!(fx.did.last(), Some(&Effect::CancelRaid));
        assert_eq!(states(&r), ["cancelled", "cancelled", "pending"]);
        // Gone during the hold: noted on its step, and the hold carries on.
        assert!(gone.raid_went("pal", 10_000));
        assert_eq!(gone.next(10_000), Next::Wait(Some(25_000)));
        assert!(gone.cancel(10_000).unwrap());
        assert_eq!(states(&gone), ["done", "cancelled", "pending"]);
    }

    #[test]
    fn without_config_end_stream_just_stops() {
        let mut r = Run::new(default_steps(), false, 0, 1000);
        let mut fx = Fake::default();
        assert_eq!(drive(&mut r, 0, &mut fx), Next::Idle);
        assert_eq!(fx.did, vec![Effect::StopOutputs, Effect::StopRecording]);
        let v = r.view(0);
        assert_eq!(v["configured"], false);
        assert_eq!(v["state"], "done");
        assert_eq!(v["steps"][0]["kind"], "stop-outputs");
    }

    #[test]
    fn every_change_bumps_the_rev() {
        let mut r = run_of(ISSUE);
        let a = r.rev();
        drive(&mut r, 0, &mut Fake::default());
        let b = r.rev();
        assert!(b > a);
        assert_eq!(r.next(1), Next::Wait(Some(19_999)));
        assert_eq!(r.rev(), b, "waiting changes nothing");
    }
}
