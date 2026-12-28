// SPDX-License-Identifier: AGPL-3.0-or-later
//! The supervisor: keeps every unit (source, compositor, destination) running, and when one
//! fails or stalls, marks it offline and restarts it with backoff — without touching the rest.
//!
//! It's media-agnostic and clock-injected: the engine calls [`Supervisor::tick`] on a timer,
//! tests call it with a fake clock.
//!
//! Starting and stopping a unit can block — a device that's gone, a portal that never answers.
//! The engine holds the supervisor's lock while it ticks, and the status API and going off air
//! wait on that lock, so those calls run on a thread of their own. The supervisor waits for
//! one briefly ([`QUICK`]); one that takes longer leaves its unit busy, and a later tick picks
//! up the result.

use std::collections::BTreeMap;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use serde::Serialize;

pub use castwright_core::unit::{Unit, UnitHealth};

/// The state the supervisor publishes for each unit.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum UnitState {
    Starting,
    Live {
        #[serde(skip_serializing_if = "Option::is_none")]
        fps: Option<f32>,
    },
    Stalled,
    Offline {
        reason: String,
        retry_in_ms: u64,
    },
    /// It crashed too often ([`Backoff::give_up`]) and stays down until [`Supervisor::restart`].
    Failed {
        reason: String,
    },
    Stopped,
}

/// Restart policy: 1 s, 2 s, 4 s, 8 s … capped, reset after a unit stays live long enough.
/// A patient unit ([`Supervisor::add_patient`]) that keeps failing the same way keeps
/// doubling past `max`, up to `same_failure_max` (castwright#500).
#[derive(Debug, Clone)]
pub struct Backoff {
    pub initial: Duration,
    pub max: Duration,
    /// The cap for a patient unit that fails with the same reason again and again — a mic
    /// receiver with its transmitter off. A different reason drops back to `max`.
    pub same_failure_max: Duration,
    /// A unit that stays live this long gets its backoff reset.
    pub stable_after: Duration,
    /// A unit that's been stalled this long gets restarted.
    pub restart_stalled_after: Duration,
    /// `(n, within)`: a unit that goes down `n` times within `within` stays down
    /// ([`UnitState::Failed`]) until [`Supervisor::restart`]. `None`: always restart, which
    /// is what sources and destinations want. Plugins give up (#235).
    pub give_up: Option<(u32, Duration)>,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            initial: Duration::from_secs(1),
            max: Duration::from_secs(8),
            same_failure_max: Duration::from_secs(120),
            stable_after: Duration::from_secs(30),
            restart_stalled_after: Duration::from_secs(5),
            give_up: None,
        }
    }
}

/// A unit's published snapshot.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UnitStatus {
    #[serde(flatten)]
    pub state: UnitState,
    pub restarts: u32,
    /// How long the unit has been without output (stalled or offline), if it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub down_for_ms: Option<u64>,
    /// How long since the unit last gave output, counting a first start that hasn't given any
    /// yet (`down_for_ms` waits for a failure). For preflight, not published.
    #[serde(skip)]
    pub no_output_for: Option<Duration>,
    /// What the unit measures beside its state (a destination's `kbps`, `backlog_ms`), while
    /// it runs.
    #[serde(flatten)]
    pub metrics: BTreeMap<&'static str, f64>,
    /// What the unit names beside its state (an encoder's `encoder` element), while it runs.
    #[serde(flatten)]
    pub labels: BTreeMap<&'static str, String>,
}

struct Slot {
    id: String,
    /// `None` while a start or stop runs on its own thread.
    unit: Option<Box<dyn Unit>>,
    phase: Phase,
    restarts: u32,
    backoff: Duration,
    /// When the unit last stopped producing output; cleared when it's live again.
    down_since: Option<Instant>,
    /// When the unit was added or last went down; cleared when it's live.
    no_output_since: Option<Instant>,
    /// The unit's metrics from its last poll.
    metrics: Vec<(&'static str, f64)>,
    labels: Vec<(&'static str, String)>,
    /// When it went down lately, for [`Backoff::give_up`].
    downs: std::collections::VecDeque<Instant>,
    /// Restarts so far when it last went down, to say how many it took to come back.
    restarts_at_down: u32,
    /// Down and back transitions not yet collected by [`Supervisor::take_transitions`].
    transitions: Vec<Transition>,
    /// Backs off up to [`Backoff::same_failure_max`] when it keeps failing the same way.
    patient: bool,
    /// Why it last failed, to tell a repeat from a new failure. Cleared once it's stable.
    last_failure: Option<String>,
}

/// A unit going down or coming back (castwright/castwright#436). The supervisor logs each one;
/// the engine collects them to look into the cause (e.g. whether a camera still answers ping).
#[derive(Debug, Clone, PartialEq)]
pub enum Transition {
    Down {
        id: String,
        reason: String,
    },
    Back {
        id: String,
        after: Duration,
        restarts: u32,
    },
}

/// "3m 12s", "45s", "1h 2m": how long a unit was down, in a log line.
pub fn human(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m {}s", s / 60, s % 60),
        _ => format!("{}h {}m", s / 3600, s % 3600 / 60),
    }
}

/// The unit has stopped producing output: note when, once, and say so.
fn mark_down(slot: &mut Slot, now: Instant, reason: &str) {
    if slot.down_since.is_some() {
        return;
    }
    slot.down_since = Some(now);
    slot.no_output_since.get_or_insert(now);
    slot.restarts_at_down = slot.restarts;
    tracing::warn!(unit = %slot.id, reason, "{} went down: {reason}", slot.id);
    slot.transitions.push(Transition::Down {
        id: slot.id.clone(),
        reason: reason.to_string(),
    });
}

/// The unit is live again: say how long it was down and how many restarts it took.
fn mark_back(slot: &mut Slot, now: Instant) {
    slot.no_output_since = None;
    let Some(since) = slot.down_since.take() else {
        return;
    };
    let after = now.saturating_duration_since(since);
    let restarts = slot.restarts.saturating_sub(slot.restarts_at_down);
    tracing::info!(
        unit = %slot.id,
        down_ms = after.as_millis() as u64,
        restarts,
        "{} is back after {} ({restarts} restart{})",
        slot.id,
        human(after),
        if restarts == 1 { "" } else { "s" }
    );
    slot.transitions.push(Transition::Back {
        id: slot.id.clone(),
        after,
        restarts,
    });
}

/// How long the supervisor waits for a start or stop before leaving it to finish on its own.
pub const QUICK: Duration = Duration::from_millis(250);

/// How long a unit may take to stop before the supervisor logs it.
const SLOW_STOP: Duration = Duration::from_secs(2);

/// What a unit's thread does.
#[derive(Clone, Copy, PartialEq)]
enum Op {
    /// Start it (stopping it first when it's a restart). A failed start is stopped again, so
    /// nothing it half-opened stays held.
    Start { restarting: bool },
    /// Stop it: it failed or stalled.
    Stop,
}

/// A finished [`Op`]: the unit back, and how a start went.
struct Done {
    unit: Box<dyn Unit>,
    started: Option<Result<(), String>>,
}

fn stop_timed(id: &str, unit: &mut dyn Unit) {
    let t = Instant::now();
    unit.stop();
    let took = t.elapsed();
    if took > SLOW_STOP {
        tracing::warn!(unit = %id, ?took, "slow to stop");
    }
}

/// Run `op` on a thread of its own; the result comes back on the receiver.
fn spawn_op(id: &str, mut unit: Box<dyn Unit>, op: Op) -> Receiver<Done> {
    let (tx, rx) = mpsc::channel();
    let id = id.to_string();
    let thread = std::thread::Builder::new()
        .name(format!("unit {id}"))
        .spawn(move || {
            let started = match op {
                Op::Stop => {
                    stop_timed(&id, unit.as_mut());
                    None
                }
                Op::Start { restarting } => {
                    if restarting {
                        stop_timed(&id, unit.as_mut());
                    }
                    let r = unit.start();
                    if r.is_err() {
                        stop_timed(&id, unit.as_mut());
                    }
                    Some(r)
                }
            };
            let _ = tx.send(Done { unit, started });
        });
    if let Err(e) = thread {
        tracing::error!(%e, "couldn't start a unit thread");
    }
    rx
}

enum Phase {
    Running {
        live_since: Option<Instant>,
        stalled_since: Option<Instant>,
        last: UnitHealth,
    },
    Waiting {
        until: Instant,
        reason: String,
    },
    /// Down too often: waits for [`Supervisor::restart`].
    GaveUp {
        reason: String,
    },
    /// A start or stop is still running on the unit's thread.
    Busy {
        rx: Receiver<Done>,
        op: Op,
        /// Why it's being stopped, for a stop.
        reason: Option<String>,
    },
    Stopped,
}

pub struct Supervisor {
    policy: Backoff,
    slots: BTreeMap<String, Slot>,
}

impl Supervisor {
    pub fn new(policy: Backoff) -> Self {
        Self {
            policy,
            slots: BTreeMap::new(),
        }
    }

    /// Add a unit and start it now. A unit that fails to start goes straight into backoff.
    pub fn add(&mut self, id: impl Into<String>, unit: Box<dyn Unit>, now: Instant) {
        self.add_unit(id.into(), unit, false, now);
    }

    /// [`Supervisor::add`], for a unit that may stay down a long time for the same reason —
    /// an audio input whose device is gone. Its first retries are as quick as any unit's;
    /// past [`Backoff::max`], a repeat of the same failure keeps doubling the wait up to
    /// [`Backoff::same_failure_max`] (castwright#500).
    pub fn add_patient(&mut self, id: impl Into<String>, unit: Box<dyn Unit>, now: Instant) {
        self.add_unit(id.into(), unit, true, now);
    }

    fn add_unit(&mut self, id: String, unit: Box<dyn Unit>, patient: bool, now: Instant) {
        let mut slot = Slot {
            id: id.clone(),
            unit: Some(unit),
            phase: Phase::Stopped,
            restarts: 0,
            backoff: self.policy.initial,
            down_since: None,
            no_output_since: Some(now),
            metrics: Vec::new(),
            labels: Vec::new(),
            downs: Default::default(),
            restarts_at_down: 0,
            transitions: Vec::new(),
            patient,
            last_failure: None,
        };
        begin(
            &mut slot,
            &self.policy,
            now,
            Op::Start { restarting: false },
            None,
        );
        self.slots.insert(id, slot);
    }

    /// Stop and forget a unit. Waits for the stop only briefly: a unit that takes longer
    /// finishes stopping on its own thread.
    pub fn remove(&mut self, id: &str) {
        let Some(slot) = self.slots.remove(id) else {
            return;
        };
        let id = slot.id;
        let rx = match (slot.unit, slot.phase) {
            (Some(unit), _) => spawn_op(&id, unit, Op::Stop),
            // Mid start or stop: stop it once that's done.
            (None, Phase::Busy { rx, .. }) => {
                let (tx, out) = mpsc::channel();
                let thread_id = id.clone();
                let _ = std::thread::Builder::new()
                    .name(format!("unit {id}"))
                    .spawn(move || {
                        if let Ok(mut done) = rx.recv() {
                            stop_timed(&thread_id, done.unit.as_mut());
                            let _ = tx.send(Done {
                                unit: done.unit,
                                started: None,
                            });
                        }
                    });
                out
            }
            (None, _) => return,
        };
        if let Err(RecvTimeoutError::Timeout) = rx.recv_timeout(QUICK) {
            tracing::info!(unit = %id, "still stopping; finishing in the background");
        }
    }

    /// Start a unit again now, with its backoff and its count of crashes cleared: the way out
    /// of [`UnitState::Failed`]. A running unit is stopped first. `false` when there's no
    /// such unit, or it's mid start or stop.
    pub fn restart(&mut self, id: &str, now: Instant) -> bool {
        let Some(slot) = self.slots.get_mut(id) else {
            return false;
        };
        if matches!(slot.phase, Phase::Busy { .. }) {
            return false;
        }
        slot.downs.clear();
        slot.backoff = self.policy.initial;
        slot.last_failure = None;
        slot.restarts += 1;
        let policy = self.policy.clone();
        begin(slot, &policy, now, Op::Start { restarting: true }, None);
        true
    }

    /// Whether the supervisor has a unit `id`.
    pub fn contains(&self, id: &str) -> bool {
        self.slots.contains_key(id)
    }

    /// Stop every unit and wait for each — for shutting down.
    pub fn stop_all(&mut self) {
        for slot in self.slots.values_mut() {
            if let Phase::Busy { rx, .. } = &slot.phase
                && let Ok(done) = rx.recv()
            {
                slot.unit = Some(done.unit);
            }
            if let Some(unit) = slot.unit.as_mut() {
                stop_timed(&slot.id, unit.as_mut());
            }
            slot.phase = Phase::Stopped;
        }
    }

    /// Poll every unit once and advance its state. Cheap; the engine calls it a few times a second.
    pub fn tick(&mut self, now: Instant) {
        let policy = self.policy.clone();
        for slot in self.slots.values_mut() {
            match &mut slot.phase {
                Phase::Stopped | Phase::GaveUp { .. } => {}
                Phase::Busy { rx, .. } => match rx.try_recv() {
                    Ok(done) => finish(slot, &policy, now, done),
                    Err(mpsc::TryRecvError::Empty) => {}
                    Err(mpsc::TryRecvError::Disconnected) => {
                        tracing::error!(unit = %slot.id, "unit thread died");
                        slot.phase = Phase::Stopped;
                    }
                },
                Phase::Waiting { until, .. } => {
                    if now >= *until {
                        slot.restarts += 1;
                        begin(slot, &policy, now, Op::Start { restarting: true }, None);
                    }
                }
                Phase::Running { .. } => {
                    let Some(unit) = slot.unit.as_mut() else {
                        continue;
                    };
                    let health = unit.health();
                    slot.metrics = unit.metrics();
                    slot.labels = unit.labels();
                    let Phase::Running {
                        live_since,
                        stalled_since,
                        last,
                    } = &mut slot.phase
                    else {
                        unreachable!()
                    };
                    // Live (true) or stalled (false), noted once the phase isn't borrowed.
                    let mut change = None;
                    match &health {
                        UnitHealth::Starting => {}
                        UnitHealth::Live { .. } => {
                            *stalled_since = None;
                            change = Some(true);
                            let since = *live_since.get_or_insert(now);
                            if now.duration_since(since) >= policy.stable_after {
                                slot.backoff = policy.initial;
                                slot.last_failure = None;
                            }
                        }
                        UnitHealth::Stalled => {
                            *live_since = None;
                            change = Some(false);
                            let since = *stalled_since.get_or_insert(now);
                            if now.duration_since(since) >= policy.restart_stalled_after {
                                fail(slot, &policy, now, "stalled — no output".into());
                                continue;
                            }
                        }
                        UnitHealth::Failed(reason) => {
                            let reason = reason.clone();
                            fail(slot, &policy, now, reason);
                            continue;
                        }
                    }
                    *last = health;
                    match change {
                        Some(true) => mark_back(slot, now),
                        Some(false) => mark_down(slot, now, "no new frames"),
                        None => {}
                    }
                }
            }
        }
    }

    /// The down and back transitions since the last call, oldest first per unit.
    pub fn take_transitions(&mut self) -> Vec<Transition> {
        self.slots
            .values_mut()
            .flat_map(|s| std::mem::take(&mut s.transitions))
            .collect()
    }

    /// Every unit's state right now.
    pub fn snapshot(&self, now: Instant) -> BTreeMap<String, UnitStatus> {
        self.slots
            .iter()
            .map(|(id, slot)| {
                let state = match &slot.phase {
                    Phase::Stopped => UnitState::Stopped,
                    Phase::Waiting { until, reason } => UnitState::Offline {
                        reason: reason.clone(),
                        retry_in_ms: until.saturating_duration_since(now).as_millis() as u64,
                    },
                    Phase::Busy {
                        reason: Some(r), ..
                    } => UnitState::Offline {
                        reason: r.clone(),
                        retry_in_ms: 0,
                    },
                    Phase::Busy { .. } => UnitState::Starting,
                    Phase::GaveUp { reason } => UnitState::Failed {
                        reason: reason.clone(),
                    },
                    Phase::Running { last, .. } => match last {
                        UnitHealth::Starting => UnitState::Starting,
                        UnitHealth::Live { fps } => UnitState::Live { fps: *fps },
                        UnitHealth::Stalled => UnitState::Stalled,
                        UnitHealth::Failed(r) => UnitState::Offline {
                            reason: r.clone(),
                            retry_in_ms: 0,
                        },
                    },
                };
                let down_for_ms = slot
                    .down_since
                    .map(|t| now.saturating_duration_since(t).as_millis() as u64);
                (
                    id.clone(),
                    UnitStatus {
                        state,
                        restarts: slot.restarts,
                        down_for_ms,
                        no_output_for: slot
                            .no_output_since
                            .map(|t| now.saturating_duration_since(t)),
                        metrics: if matches!(slot.phase, Phase::Running { .. }) {
                            slot.metrics.iter().copied().collect()
                        } else {
                            BTreeMap::new()
                        },
                        labels: if matches!(slot.phase, Phase::Running { .. }) {
                            slot.labels.iter().cloned().collect()
                        } else {
                            BTreeMap::new()
                        },
                    },
                )
            })
            .collect()
    }
}

/// Hand the unit to its thread for `op`, and wait [`QUICK`] for it to finish.
fn begin(slot: &mut Slot, policy: &Backoff, now: Instant, op: Op, reason: Option<String>) {
    let Some(unit) = slot.unit.take() else {
        return;
    };
    let rx = spawn_op(&slot.id, unit, op);
    match rx.recv_timeout(QUICK) {
        Ok(done) => {
            slot.phase = Phase::Busy { rx, op, reason };
            finish(slot, policy, now, done);
        }
        Err(_) => slot.phase = Phase::Busy { rx, op, reason },
    }
}

/// A unit's thread is done: take the unit back and move on.
fn finish(slot: &mut Slot, policy: &Backoff, now: Instant, done: Done) {
    let Phase::Busy { op, reason, .. } = std::mem::replace(&mut slot.phase, Phase::Stopped) else {
        return;
    };
    slot.unit = Some(done.unit);
    match (op, done.started) {
        (Op::Start { .. }, Some(Ok(()))) => {
            slot.phase = Phase::Running {
                live_since: None,
                stalled_since: None,
                last: UnitHealth::Starting,
            };
        }
        (Op::Start { .. }, Some(Err(reason))) => wait(slot, policy, now, reason),
        (_, _) => wait(slot, policy, now, reason.unwrap_or_default()),
    }
}

/// Stop a unit that failed, then back off before restarting it.
fn fail(slot: &mut Slot, policy: &Backoff, now: Instant, reason: String) {
    mark_down(slot, now, &reason);
    begin(slot, policy, now, Op::Stop, Some(reason));
}

fn wait(slot: &mut Slot, policy: &Backoff, now: Instant, reason: String) {
    mark_down(slot, now, &reason);
    if let Some((n, within)) = policy.give_up {
        slot.downs.push_back(now);
        while slot
            .downs
            .front()
            .is_some_and(|t| now.duration_since(*t) > within)
        {
            slot.downs.pop_front();
        }
        if slot.downs.len() as u32 >= n {
            tracing::warn!(unit = %slot.id, downs = n, ?within, "down too often; giving up");
            slot.phase = Phase::GaveUp { reason };
            return;
        }
    }
    // A patient unit failing the same way again may wait longer than `max`; anything else
    // (or a new reason) stays within it.
    let repeat = slot.patient && slot.last_failure.as_deref() == Some(reason.as_str());
    let cap = if repeat {
        policy.same_failure_max.max(policy.max)
    } else {
        policy.max
    };
    slot.backoff = slot.backoff.min(cap);
    if repeat && slot.backoff > policy.max {
        tracing::info!(
            unit = %slot.id,
            retry_in_ms = slot.backoff.as_millis() as u64,
            "{} still down the same way; next try in {}",
            slot.id,
            human(slot.backoff)
        );
    }
    slot.phase = Phase::Waiting {
        until: now + slot.backoff,
        reason: reason.clone(),
    };
    slot.backoff = (slot.backoff * 2).min(cap);
    slot.last_failure = Some(reason);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// A unit whose health the test scripts, and which counts starts and stops.
    #[derive(Clone, Default)]
    struct Fake(Arc<Mutex<FakeState>>);
    #[derive(Default)]
    struct FakeState {
        health: Option<UnitHealth>,
        fail_start: bool,
        /// What a failed start says; "can't open device" when unset.
        fail_reason: Option<String>,
        starts: u32,
        stops: u32,
        /// How long start and stop block.
        slow: Duration,
        /// A stop blocks until this hears from the test (or its sender drops)…
        stop_gate: Option<Receiver<()>>,
        /// …and says so here once it's done.
        stopped: Option<mpsc::Sender<()>>,
    }
    impl Fake {
        fn set(&self, h: UnitHealth) {
            self.0.lock().unwrap().health = Some(h);
        }
        fn fail_start(&self, yes: bool) {
            self.0.lock().unwrap().fail_start = yes;
        }
        fn fail_with(&self, reason: &str) {
            let mut s = self.0.lock().unwrap();
            s.fail_start = true;
            s.fail_reason = Some(reason.into());
        }
        fn starts(&self) -> u32 {
            self.0.lock().unwrap().starts
        }
        fn stops(&self) -> u32 {
            self.0.lock().unwrap().stops
        }
        fn slow(&self, d: Duration) {
            self.0.lock().unwrap().slow = d;
        }
        /// Hold the next stop until `gate` hears, and tell `stopped` when it's done: the test
        /// says when the stop ends instead of guessing how long a sleep covers.
        fn hold_stop(&self, gate: Receiver<()>, stopped: mpsc::Sender<()>) {
            let mut s = self.0.lock().unwrap();
            s.stop_gate = Some(gate);
            s.stopped = Some(stopped);
        }
        fn pause(&self) {
            let d = self.0.lock().unwrap().slow;
            std::thread::sleep(d);
        }
    }
    impl Unit for Fake {
        fn start(&mut self) -> Result<(), String> {
            self.pause();
            let mut s = self.0.lock().unwrap();
            s.starts += 1;
            if s.fail_start {
                Err(s
                    .fail_reason
                    .clone()
                    .unwrap_or_else(|| "can't open device".into()))
            } else {
                Ok(())
            }
        }
        fn stop(&mut self) {
            self.pause();
            let gate = self.0.lock().unwrap().stop_gate.take();
            if let Some(gate) = gate {
                let _ = gate.recv();
            }
            let mut s = self.0.lock().unwrap();
            s.stops += 1;
            if let Some(stopped) = s.stopped.take() {
                let _ = stopped.send(());
            }
        }
        fn health(&mut self) -> UnitHealth {
            self.0
                .lock()
                .unwrap()
                .health
                .clone()
                .unwrap_or(UnitHealth::Starting)
        }
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn no_output_counts_a_first_start_and_carries_through_retries() {
        let (mut sup, f, t0) = (
            Supervisor::new(Backoff::default()),
            Fake::default(),
            Instant::now(),
        );
        sup.add("window", Box::new(f.clone()), t0);
        let quiet = |s: &Supervisor, n| s.snapshot(t0 + secs(n))["window"].no_output_for;
        sup.tick(t0 + secs(20));
        assert_eq!(quiet(&sup, 20), Some(secs(20)), "never live yet");
        assert_eq!(sup.snapshot(t0 + secs(20))["window"].down_for_ms, None);
        // The picker times out and it starts over: still the same wait.
        f.set(UnitHealth::Failed("nobody picked".into()));
        sup.tick(t0 + secs(300));
        f.set(UnitHealth::Starting);
        sup.tick(t0 + secs(302));
        assert_eq!(state(&sup, "window", t0 + secs(303)), UnitState::Starting);
        assert_eq!(quiet(&sup, 303), Some(secs(303)));
        f.set(UnitHealth::Live { fps: None });
        sup.tick(t0 + secs(310));
        assert_eq!(quiet(&sup, 310), None);
        f.set(UnitHealth::Failed("the window closed".into()));
        sup.tick(t0 + secs(400));
        assert_eq!(
            quiet(&sup, 405),
            Some(secs(5)),
            "counted from when it went down"
        );
    }

    fn state(sup: &Supervisor, id: &str, now: Instant) -> UnitState {
        sup.snapshot(now)[id].state.clone()
    }

    #[test]
    fn unit_goes_from_starting_to_live() {
        let t0 = Instant::now();
        let mut sup = Supervisor::new(Backoff::default());
        let cam = Fake::default();
        sup.add("cam", Box::new(cam.clone()), t0);
        assert_eq!(state(&sup, "cam", t0), UnitState::Starting);
        cam.set(UnitHealth::Live { fps: Some(30.0) });
        sup.tick(t0 + secs(1));
        assert_eq!(state(&sup, "cam", t0), UnitState::Live { fps: Some(30.0) });
        assert_eq!(cam.starts(), 1);
    }

    #[test]
    fn failure_takes_only_that_unit_offline_and_restarts_it_with_backoff() {
        let t0 = Instant::now();
        let mut sup = Supervisor::new(Backoff::default());
        let (a, b) = (Fake::default(), Fake::default());
        sup.add("a", Box::new(a.clone()), t0);
        sup.add("b", Box::new(b.clone()), t0);
        a.set(UnitHealth::Live { fps: None });
        b.set(UnitHealth::Live { fps: None });
        sup.tick(t0);

        b.set(UnitHealth::Failed("device gone".into()));
        sup.tick(t0 + secs(1));
        assert_eq!(
            state(&sup, "a", t0 + secs(1)),
            UnitState::Live { fps: None },
            "a is untouched"
        );
        assert_eq!(
            state(&sup, "b", t0 + secs(1)),
            UnitState::Offline {
                reason: "device gone".into(),
                retry_in_ms: 1000
            }
        );

        // Backoff 1 s: restarted at t0+2.
        b.set(UnitHealth::Failed("still gone".into()));
        sup.tick(t0 + secs(2));
        assert_eq!(b.starts(), 2);
        // Fails again → backoff 2 s, then 4 s.
        sup.tick(t0 + secs(2));
        assert!(matches!(
            state(&sup, "b", t0 + secs(2)),
            UnitState::Offline {
                retry_in_ms: 2000,
                ..
            }
        ));
        sup.tick(t0 + secs(4));
        sup.tick(t0 + secs(4));
        assert!(matches!(
            state(&sup, "b", t0 + secs(4)),
            UnitState::Offline {
                retry_in_ms: 4000,
                ..
            }
        ));
        assert_eq!(sup.snapshot(t0)["b"].restarts, 2);
        assert_eq!(a.starts(), 1, "a never restarted");
    }

    #[test]
    fn backoff_caps_at_max() {
        let t0 = Instant::now();
        let mut sup = Supervisor::new(Backoff::default());
        let u = Fake::default();
        u.fail_start(true);
        sup.add("u", Box::new(u.clone()), t0);
        let mut now = t0;
        let mut waits = vec![];
        for _ in 0..6 {
            if let UnitState::Offline { retry_in_ms, .. } = state(&sup, "u", now) {
                waits.push(retry_in_ms);
                now += Duration::from_millis(retry_in_ms);
            }
            sup.tick(now);
        }
        assert_eq!(waits, vec![1000, 2000, 4000, 8000, 8000, 8000]);
    }

    /// Wait out each retry `n` times, noting how long the unit was told to wait.
    fn waits(sup: &mut Supervisor, id: &str, now: &mut Instant, n: usize) -> Vec<u64> {
        let mut out = vec![];
        for _ in 0..n {
            if let UnitState::Offline { retry_in_ms, .. } = state(sup, id, *now) {
                out.push(retry_in_ms / 1000);
                *now += Duration::from_millis(retry_in_ms);
            }
            sup.tick(*now);
        }
        out
    }

    #[test]
    fn a_patient_unit_failing_the_same_way_backs_off_to_two_minutes() {
        let t0 = Instant::now();
        let mut sup = Supervisor::new(Backoff::default());
        let u = Fake::default();
        u.fail_with("the DJI receiver is plugged in but has no audio input");
        sup.add_patient("mic", Box::new(u.clone()), t0);
        let mut now = t0;
        // Quick at first, like any unit, then longer while it keeps failing the same way.
        assert_eq!(
            waits(&mut sup, "mic", &mut now, 10),
            vec![1, 2, 4, 8, 16, 32, 64, 120, 120, 120]
        );
        // Still reported as down and retrying, with why.
        match state(&sup, "mic", now) {
            UnitState::Offline {
                reason,
                retry_in_ms,
            } => {
                assert!(reason.contains("no audio input"), "{reason}");
                assert_eq!(retry_in_ms, 120_000);
            }
            s => panic!("not offline: {s:?}"),
        }
        // Two hours like this is a handful of tries, not ~960 (castwright#500).
        let mut tries = 10;
        let end = t0 + secs(2 * 3600);
        while now < end {
            tries += 1;
            waits(&mut sup, "mic", &mut now, 1);
        }
        assert!(tries < 75, "{tries} tries in two hours");
    }

    #[test]
    fn a_patient_unit_comes_back_within_two_minutes_and_starts_over() {
        let t0 = Instant::now();
        let mut sup = Supervisor::new(Backoff::default());
        let u = Fake::default();
        u.fail_with("lost its transmitter");
        sup.add_patient("mic", Box::new(u.clone()), t0);
        let mut now = t0;
        waits(&mut sup, "mic", &mut now, 9);
        // The transmitter's back: the next try, at most 2 min away, gets it.
        u.fail_start(false);
        let back = now;
        waits(&mut sup, "mic", &mut now, 1);
        assert!(now - back <= secs(120));
        u.set(UnitHealth::Live { fps: None });
        sup.tick(now);
        assert!(matches!(state(&sup, "mic", now), UnitState::Live { .. }));
        // Stable for 30 s: the next failure is quick again.
        now += secs(30);
        sup.tick(now);
        u.set(UnitHealth::Failed("lost its transmitter".into()));
        sup.tick(now);
        assert_eq!(waits(&mut sup, "mic", &mut now, 1), vec![1]);
    }

    #[test]
    fn a_patient_unit_failing_different_ways_stays_within_max() {
        let t0 = Instant::now();
        let mut sup = Supervisor::new(Backoff::default());
        let u = Fake::default();
        u.fail_with("error 0");
        sup.add_patient("mic", Box::new(u.clone()), t0);
        let mut now = t0;
        let mut seen = vec![];
        for i in 1..9 {
            u.fail_with(&format!("error {}", i % 2));
            seen.extend(waits(&mut sup, "mic", &mut now, 1));
        }
        assert!(seen.iter().all(|w| *w <= 8), "{seen:?}");
    }

    #[test]
    fn a_unit_that_isnt_patient_stays_within_max_failing_the_same_way() {
        let t0 = Instant::now();
        let mut sup = Supervisor::new(Backoff::default());
        let u = Fake::default();
        u.fail_with("connection refused");
        sup.add("twitch", Box::new(u.clone()), t0);
        let mut now = t0;
        assert_eq!(
            waits(&mut sup, "twitch", &mut now, 8),
            vec![1, 2, 4, 8, 8, 8, 8, 8]
        );
    }

    #[test]
    fn backoff_resets_after_a_stable_run() {
        let t0 = Instant::now();
        let mut sup = Supervisor::new(Backoff::default());
        let u = Fake::default();
        sup.add("u", Box::new(u.clone()), t0);
        // Fail twice → next backoff would be 4 s.
        u.set(UnitHealth::Failed("x".into()));
        sup.tick(t0);
        sup.tick(t0 + secs(1));
        sup.tick(t0 + secs(1));
        sup.tick(t0 + secs(3));
        // Comes back and stays live 30 s.
        u.set(UnitHealth::Live { fps: None });
        sup.tick(t0 + secs(3));
        sup.tick(t0 + secs(34));
        // Next failure waits the initial 1 s again.
        u.set(UnitHealth::Failed("y".into()));
        sup.tick(t0 + secs(35));
        assert!(matches!(
            state(&sup, "u", t0 + secs(35)),
            UnitState::Offline {
                retry_in_ms: 1000,
                ..
            }
        ));
    }

    #[test]
    fn a_stall_is_tolerated_briefly_then_restarted() {
        let t0 = Instant::now();
        let mut sup = Supervisor::new(Backoff::default());
        let u = Fake::default();
        sup.add("mevo", Box::new(u.clone()), t0);
        u.set(UnitHealth::Live { fps: Some(30.0) });
        sup.tick(t0);
        u.set(UnitHealth::Stalled);
        sup.tick(t0 + secs(1));
        assert_eq!(state(&sup, "mevo", t0 + secs(1)), UnitState::Stalled);
        sup.tick(t0 + secs(5));
        assert_eq!(
            state(&sup, "mevo", t0 + secs(5)),
            UnitState::Stalled,
            "4 s stalled: not yet"
        );
        sup.tick(t0 + secs(6));
        assert!(
            matches!(state(&sup, "mevo", t0 + secs(6)), UnitState::Offline { .. }),
            "5 s stalled: restart"
        );
        assert_eq!(u.stops(), 1);
    }

    #[test]
    fn recovering_from_a_stall_clears_it() {
        let t0 = Instant::now();
        let mut sup = Supervisor::new(Backoff::default());
        let u = Fake::default();
        sup.add("u", Box::new(u.clone()), t0);
        u.set(UnitHealth::Stalled);
        sup.tick(t0);
        u.set(UnitHealth::Live { fps: None });
        sup.tick(t0 + secs(3));
        u.set(UnitHealth::Stalled);
        sup.tick(t0 + secs(4));
        sup.tick(t0 + secs(8));
        assert_eq!(
            state(&sup, "u", t0 + secs(8)),
            UnitState::Stalled,
            "stall clock restarted at t0+4"
        );
    }

    #[test]
    fn a_drop_out_is_reported_once_down_and_once_back_with_how_long() {
        let t0 = Instant::now();
        let mut sup = Supervisor::new(Backoff::default());
        let u = Fake::default();
        sup.add("mevo", Box::new(u.clone()), t0);
        u.set(UnitHealth::Live { fps: Some(30.0) });
        sup.tick(t0);
        assert_eq!(
            sup.take_transitions(),
            vec![],
            "live from the start is no drop-out"
        );
        // Stalls, gets restarted, fails a few times, then comes back.
        u.set(UnitHealth::Stalled);
        sup.tick(t0 + secs(1));
        u.set(UnitHealth::Failed("no route".into()));
        for s in [6, 7, 8, 10, 14, 22, 30] {
            sup.tick(t0 + secs(s));
        }
        let downs = sup.take_transitions();
        assert_eq!(
            downs,
            vec![Transition::Down {
                id: "mevo".into(),
                reason: "no new frames".into()
            }],
            "one Down for the whole outage, with the first reason"
        );
        u.set(UnitHealth::Live { fps: Some(30.0) });
        for s in [38, 39] {
            sup.tick(t0 + secs(s));
        }
        let back = sup.take_transitions();
        let [
            Transition::Back {
                id,
                after,
                restarts,
            },
        ] = back.as_slice()
        else {
            panic!("{back:?}");
        };
        assert_eq!(id, "mevo");
        assert!(
            (secs(36)..=secs(38)).contains(after),
            "down from t0+1 to about t0+38: {after:?}"
        );
        assert!(*restarts >= 2, "it took restarts to come back: {restarts}");
        assert_eq!(
            sup.take_transitions(),
            vec![],
            "nothing new while it stays live"
        );
    }

    #[test]
    fn a_unit_that_never_starts_is_one_drop_out() {
        let t0 = Instant::now();
        let mut sup = Supervisor::new(Backoff::default());
        let u = Fake::default();
        u.0.lock().unwrap().fail_start = true;
        sup.add("pixy", Box::new(u.clone()), t0);
        for s in [1, 3, 7, 15] {
            sup.tick(t0 + secs(s));
        }
        let t = sup.take_transitions();
        assert_eq!(t.len(), 1, "{t:?}");
        assert!(matches!(&t[0], Transition::Down { id, .. } if id == "pixy"));
    }

    #[test]
    fn down_time_reads_like_a_person_wrote_it() {
        assert_eq!(human(secs(0)), "0s");
        assert_eq!(human(secs(45)), "45s");
        assert_eq!(human(secs(192)), "3m 12s");
        assert_eq!(human(secs(3720)), "1h 2m");
    }

    #[test]
    fn down_time_accumulates_across_restarts_and_clears_when_live() {
        let t0 = Instant::now();
        let mut sup = Supervisor::new(Backoff::default());
        let u = Fake::default();
        sup.add("mevo", Box::new(u.clone()), t0);
        u.set(UnitHealth::Live { fps: Some(30.0) });
        sup.tick(t0);
        assert_eq!(sup.snapshot(t0)["mevo"].down_for_ms, None);
        // Stalls at t0+1, restarted at t0+6, fails again, restarted... still down at t0+70.
        u.set(UnitHealth::Stalled);
        sup.tick(t0 + secs(1));
        u.set(UnitHealth::Failed("no route".into()));
        for s in [6, 7, 8, 10, 14, 22, 30, 38, 46, 54, 62, 70] {
            sup.tick(t0 + secs(s));
        }
        assert_eq!(
            sup.snapshot(t0 + secs(70))["mevo"].down_for_ms,
            Some(69_000),
            "an operator alert can key off this"
        );
        u.set(UnitHealth::Live { fps: Some(30.0) });
        sup.tick(t0 + secs(78));
        sup.tick(t0 + secs(79));
        assert_eq!(sup.snapshot(t0 + secs(79))["mevo"].down_for_ms, None);
    }

    #[test]
    fn stop_all_stops_every_unit() {
        let t0 = Instant::now();
        let mut sup = Supervisor::new(Backoff::default());
        let (a, b) = (Fake::default(), Fake::default());
        sup.add("a", Box::new(a.clone()), t0);
        sup.add("b", Box::new(b.clone()), t0);
        sup.stop_all();
        assert_eq!((a.stops(), b.stops()), (1, 1));
        assert_eq!(state(&sup, "a", t0), UnitState::Stopped);
        sup.tick(t0 + secs(60));
        assert_eq!(a.starts(), 1, "stopped units stay stopped");
    }

    #[test]
    fn a_start_that_blocks_doesnt_hold_up_the_supervisor() {
        let t0 = Instant::now();
        let mut sup = Supervisor::new(Backoff::default());
        let u = Fake::default();
        u.slow(Duration::from_millis(800));
        let t = Instant::now();
        sup.add("mic", Box::new(u.clone()), t0);
        sup.tick(t0);
        assert!(
            t.elapsed() < Duration::from_millis(600),
            "{:?}",
            t.elapsed()
        );
        assert_eq!(state(&sup, "mic", t0), UnitState::Starting);
        // Once the start finishes, a tick picks it up.
        std::thread::sleep(Duration::from_millis(900));
        u.set(UnitHealth::Live { fps: None });
        sup.tick(t0 + secs(1));
        sup.tick(t0 + secs(1));
        assert_eq!(
            state(&sup, "mic", t0 + secs(1)),
            UnitState::Live { fps: None }
        );
        assert_eq!(u.starts(), 1);
    }

    #[test]
    fn a_failing_start_that_blocks_still_backs_off() {
        let t0 = Instant::now();
        let mut sup = Supervisor::new(Backoff::default());
        let u = Fake::default();
        u.fail_start(true);
        u.slow(Duration::from_millis(400));
        sup.add("mic", Box::new(u.clone()), t0);
        std::thread::sleep(Duration::from_millis(1000));
        sup.tick(t0 + secs(1));
        assert_eq!(
            state(&sup, "mic", t0 + secs(1)),
            UnitState::Offline {
                reason: "can't open device".into(),
                retry_in_ms: 1000
            }
        );
        assert_eq!(u.stops(), 1, "a failed start is cleaned up");
    }

    #[test]
    fn removing_a_unit_that_blocks_on_stop_returns_quickly() {
        let t0 = Instant::now();
        let mut sup = Supervisor::new(Backoff::default());
        let u = Fake::default();
        sup.add("portal", Box::new(u.clone()), t0);
        // The stop blocks until the test lets it go, so `remove` coming back at all, with the
        // stop still held, is the proof; no stopwatch on the runner (#556).
        let (open, gate) = mpsc::channel();
        let (stopped_tx, stopped) = mpsc::channel();
        u.hold_stop(gate, stopped_tx);
        let (back_tx, back) = mpsc::channel();
        std::thread::spawn(move || {
            sup.remove("portal");
            let _ = back_tx.send(sup);
        });
        let sup = back
            .recv_timeout(Duration::from_secs(10))
            .expect("remove waited for the stop");
        assert!(sup.snapshot(t0).is_empty());
        assert_eq!(u.stops(), 0, "the stop is still held");
        open.send(()).unwrap();
        stopped
            .recv_timeout(Duration::from_secs(10))
            .expect("the stop finished");
        assert_eq!(u.stops(), 1, "it still stops, in the background");
    }

    #[test]
    fn stop_all_waits_for_a_start_in_progress() {
        let t0 = Instant::now();
        let mut sup = Supervisor::new(Backoff::default());
        let u = Fake::default();
        u.slow(Duration::from_millis(500));
        sup.add("mic", Box::new(u.clone()), t0);
        sup.stop_all();
        assert_eq!((u.starts(), u.stops()), (1, 1));
        assert_eq!(state(&sup, "mic", t0), UnitState::Stopped);
    }

    #[test]
    fn a_unit_that_keeps_failing_gives_up_until_restarted() {
        let t0 = Instant::now();
        let mut sup = Supervisor::new(Backoff {
            give_up: Some((3, secs(60))),
            ..Backoff::default()
        });
        let p = Fake::default();
        p.fail_start(true);
        sup.add("plugin", Box::new(p.clone()), t0);
        // Down once at t0; restarted (and down again) at t0+1 and t0+3: three in a minute.
        for t in [1, 3, 7, 15] {
            sup.tick(t0 + secs(t));
        }
        assert_eq!(p.starts(), 3, "no fourth start");
        assert_eq!(
            state(&sup, "plugin", t0 + secs(20)),
            UnitState::Failed {
                reason: "can't open device".into()
            }
        );
        sup.tick(t0 + secs(100));
        assert_eq!(p.starts(), 3, "it stays down");

        p.fail_start(false);
        assert!(sup.restart("plugin", t0 + secs(101)));
        assert_eq!(p.starts(), 4);
        assert_eq!(state(&sup, "plugin", t0 + secs(101)), UnitState::Starting);
        assert!(!sup.restart("nope", t0));
    }

    #[test]
    fn downs_spread_out_never_give_up() {
        let t0 = Instant::now();
        let mut sup = Supervisor::new(Backoff {
            give_up: Some((3, secs(10))),
            ..Backoff::default()
        });
        let p = Fake::default();
        sup.add("plugin", Box::new(p.clone()), t0);
        let mut t = t0;
        for _ in 0..5 {
            p.set(UnitHealth::Failed("exited".into()));
            sup.tick(t);
            // Back up after its backoff, and live for a while.
            p.set(UnitHealth::Live { fps: None });
            t += secs(9);
            sup.tick(t);
            sup.tick(t + secs(1));
            t += secs(30);
            sup.tick(t);
        }
        assert_eq!(state(&sup, "plugin", t), UnitState::Live { fps: None });
    }

    #[test]
    fn metrics_and_labels_flatten_into_the_unit() {
        let s = UnitStatus {
            state: UnitState::Live { fps: None },
            restarts: 0,
            down_for_ms: None,
            no_output_for: None,
            metrics: BTreeMap::from([("frames_in", 300.0)]),
            labels: BTreeMap::from([("encoder", "vah264enc".to_string())]),
        };
        assert_eq!(
            serde_json::to_value(&s).unwrap(),
            serde_json::json!({"state": "live", "restarts": 0, "frames_in": 300.0, "encoder": "vah264enc"})
        );
    }

    #[test]
    fn snapshot_serializes_for_the_api() {
        let s = UnitStatus {
            state: UnitState::Offline {
                reason: "gone".into(),
                retry_in_ms: 2000,
            },
            restarts: 3,
            down_for_ms: Some(65000),
            no_output_for: None,
            metrics: BTreeMap::new(),
            labels: BTreeMap::new(),
        };
        assert_eq!(
            serde_json::to_value(&s).unwrap(),
            serde_json::json!({"state": "offline", "reason": "gone", "retry_in_ms": 2000, "restarts": 3, "down_for_ms": 65000})
        );
    }
}
