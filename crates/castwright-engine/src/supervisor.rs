// SPDX-License-Identifier: AGPL-3.0-or-later
//! The supervisor: keeps every unit (source, compositor, destination) running, and when one
//! fails or stalls, marks it offline and restarts it with backoff — without touching the rest.
//!
//! It's media-agnostic and clock-injected: the engine calls [`Supervisor::tick`] on a timer,
//! tests call it with a fake clock.

use std::collections::BTreeMap;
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
    Stopped,
}

/// Restart policy: 1 s, 2 s, 4 s, 8 s … capped, reset after a unit stays live long enough.
#[derive(Debug, Clone)]
pub struct Backoff {
    pub initial: Duration,
    pub max: Duration,
    /// A unit that stays live this long gets its backoff reset.
    pub stable_after: Duration,
    /// A unit that's been stalled this long gets restarted.
    pub restart_stalled_after: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            initial: Duration::from_secs(1),
            max: Duration::from_secs(8),
            stable_after: Duration::from_secs(30),
            restart_stalled_after: Duration::from_secs(5),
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
    /// What the unit measures beside its state (a destination's `kbps`, `backlog_ms`), while
    /// it runs.
    #[serde(flatten)]
    pub metrics: BTreeMap<&'static str, f64>,
}

struct Slot {
    id: String,
    unit: Box<dyn Unit>,
    phase: Phase,
    restarts: u32,
    backoff: Duration,
    /// When the unit last stopped producing output; cleared when it's live again.
    down_since: Option<Instant>,
    /// The unit's metrics from its last poll.
    metrics: Vec<(&'static str, f64)>,
}

impl Slot {
    /// Stop the unit, and say so when that takes long: everything else waits on it — the
    /// supervisor is locked while a unit stops, so a slow stop stalls the status API and going
    /// off air.
    fn stop(&mut self) {
        let t = Instant::now();
        self.unit.stop();
        let took = t.elapsed();
        if took > SLOW_STOP {
            tracing::warn!(unit = %self.id, ?took, "slow to stop");
        }
    }
}

/// How long a unit may take to stop before the supervisor logs it.
const SLOW_STOP: Duration = Duration::from_secs(2);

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
        let id: String = id.into();
        let mut slot = Slot {
            id: id.clone(),
            unit,
            phase: Phase::Stopped,
            restarts: 0,
            backoff: self.policy.initial,
            down_since: None,
            metrics: Vec::new(),
        };
        start(&mut slot, &self.policy, now, false);
        self.slots.insert(id, slot);
    }

    /// Stop and forget a unit.
    pub fn remove(&mut self, id: &str) {
        if let Some(mut slot) = self.slots.remove(id) {
            slot.stop();
        }
    }

    pub fn stop_all(&mut self) {
        for slot in self.slots.values_mut() {
            slot.stop();
            slot.phase = Phase::Stopped;
        }
    }

    /// Poll every unit once and advance its state. Cheap; the engine calls it a few times a second.
    pub fn tick(&mut self, now: Instant) {
        let policy = self.policy.clone();
        for slot in self.slots.values_mut() {
            match &mut slot.phase {
                Phase::Stopped => {}
                Phase::Waiting { until, .. } => {
                    if now >= *until {
                        slot.restarts += 1;
                        start(slot, &policy, now, true);
                    }
                }
                Phase::Running { .. } => {
                    let health = slot.unit.health();
                    slot.metrics = slot.unit.metrics();
                    let Phase::Running {
                        live_since,
                        stalled_since,
                        last,
                    } = &mut slot.phase
                    else {
                        unreachable!()
                    };
                    match &health {
                        UnitHealth::Starting => {}
                        UnitHealth::Live { .. } => {
                            *stalled_since = None;
                            slot.down_since = None;
                            let since = *live_since.get_or_insert(now);
                            if now.duration_since(since) >= policy.stable_after {
                                slot.backoff = policy.initial;
                            }
                        }
                        UnitHealth::Stalled => {
                            *live_since = None;
                            slot.down_since.get_or_insert(now);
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
                }
            }
        }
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
                        metrics: if matches!(slot.phase, Phase::Running { .. }) {
                            slot.metrics.iter().copied().collect()
                        } else {
                            BTreeMap::new()
                        },
                    },
                )
            })
            .collect()
    }
}

fn start(slot: &mut Slot, policy: &Backoff, now: Instant, restarting: bool) {
    if restarting {
        slot.stop();
    }
    match slot.unit.start() {
        Ok(()) => {
            slot.phase = Phase::Running {
                live_since: None,
                stalled_since: None,
                last: UnitHealth::Starting,
            };
        }
        Err(reason) => fail(slot, policy, now, reason),
    }
}

fn fail(slot: &mut Slot, policy: &Backoff, now: Instant, reason: String) {
    slot.stop();
    slot.down_since.get_or_insert(now);
    slot.phase = Phase::Waiting {
        until: now + slot.backoff,
        reason,
    };
    slot.backoff = (slot.backoff * 2).min(policy.max);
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
        starts: u32,
        stops: u32,
    }
    impl Fake {
        fn set(&self, h: UnitHealth) {
            self.0.lock().unwrap().health = Some(h);
        }
        fn fail_start(&self, yes: bool) {
            self.0.lock().unwrap().fail_start = yes;
        }
        fn starts(&self) -> u32 {
            self.0.lock().unwrap().starts
        }
        fn stops(&self) -> u32 {
            self.0.lock().unwrap().stops
        }
    }
    impl Unit for Fake {
        fn start(&mut self) -> Result<(), String> {
            let mut s = self.0.lock().unwrap();
            s.starts += 1;
            if s.fail_start {
                Err("can't open device".into())
            } else {
                Ok(())
            }
        }
        fn stop(&mut self) {
            self.0.lock().unwrap().stops += 1;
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
    fn snapshot_serializes_for_the_api() {
        let s = UnitStatus {
            state: UnitState::Offline {
                reason: "gone".into(),
                retry_in_ms: 2000,
            },
            restarts: 3,
            down_for_ms: Some(65000),
            metrics: BTreeMap::new(),
        };
        assert_eq!(
            serde_json::to_value(&s).unwrap(),
            serde_json::json!({"state": "offline", "reason": "gone", "retry_in_ms": 2000, "restarts": 3, "down_for_ms": 65000})
        );
    }
}
