// SPDX-License-Identifier: AGPL-3.0-or-later
//! The alert queue (#223): one queue in the engine that every alert box plays from.
//!
//! **Why the engine and not the page.** Pause, skip and the queue length have to be the same
//! for every client: the browser source on program, a second one in the desk's preview, the
//! desk's Alerts strip and a Stream Deck key. A queue in each page would drift (two sources
//! would each keep their own pause), a skip would reach only the pages that heard it, and a
//! page that reloads would lose what was waiting. In the engine there's one queue, a
//! reconnecting page picks up the alert already on screen, and the desk can show the truth.
//!
//! - Each new stream event whose kind is turned on in `[alerts]` (and meets its minimum, see
//!   [`castwright_core::alerts`]) joins the queue. One event is one alert: a gift of 20 subs
//!   is one event, so it's one alert. Test events (`stream-events.test`) join too, so a kind
//!   can be tried before it goes on air.
//! - Alerts play one at a time for their kind's `duration_ms`, with `gap_ms` of quiet between
//!   them. Never two at once.
//! - A moderator's removal (`stream.removed`) pulls that user's alerts from the queue before
//!   they play, and ends one that's on screen. A removed message leaves its alert too.
//! - `stream-events.alerts` {pause?, skip?}: pause holds the queue (the alert on screen
//!   finishes), resume lets it go, skip ends the alert on screen now. With no params it just
//!   reads the state. Over HTTP: `GET`/`POST /stream-events/alerts`.
//! - `stream-events.replay` {id}: this stream's event `id` plays again as an alert, even below
//!   its kind's minimum. Only the alert: nothing is recorded, nothing counts twice. Its kind
//!   must be turned on. Over HTTP: `POST /stream-events/replay`.
//! - `stream.alerts` (event) and `alerts` in `hello`'s `stream_events`: {paused, queued,
//!   current}, sent whenever any of them changes. `current` is the alert on screen or `null`:
//!   {seq, id, kind, platform, user, text, amount?, message?, sound?, volume, duration_ms,
//!   remaining_ms, replay, test}. `seq` is new for every alert played, so a page starts its
//!   animation when `seq` changes. `sound` is a path on the engine (`/overlays/sounds/<kind>`)
//!   when the kind names a sound file. `message` is left out for the overlay token unless it
//!   connected with `messages=1`.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use castwright_core::alerts::{AlertsConfig, kind_name, render};
use castwright_core::stream_events::{Amount, Kind, Platform, Removed, StreamEvent};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::Role;
use crate::{ApiError, AppState, Reply};

/// The most alerts that wait. Past this a new one is dropped (a follow flood shouldn't hold
/// the box for an hour).
pub const MAX_QUEUED: usize = 100;

/// One alert, as it waits and as it plays.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Alert {
    /// Which play this is: new for each alert started, replays included.
    pub seq: u64,
    /// The stream event's id.
    pub id: u64,
    pub kind: Kind,
    pub platform: Platform,
    /// The name to show.
    pub user: String,
    /// The template, filled in.
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<Amount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Where the page fetches its sound, if its kind has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sound: Option<String>,
    pub volume: f32,
    pub duration_ms: u64,
    pub replay: bool,
    pub test: bool,
}

/// What the queue should do next, for its owner to carry out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum After {
    /// Nothing more.
    Nothing,
    /// An alert started: end it (`finish(seq)`) after this long.
    EndIn(u64, Duration),
    /// The screen went quiet: start the next one (`gap_over()`) after this long.
    GapFor(Duration),
}

/// The queue itself: no clocks, no channels, so it can be tested as it is.
#[derive(Debug, Default)]
pub struct Queue {
    paused: bool,
    waiting: VecDeque<Alert>,
    current: Option<(Alert, Instant)>,
    /// Between two alerts: nothing starts until the gap is over.
    in_gap: bool,
    next_seq: u64,
    gap: Duration,
}

impl Queue {
    pub fn new(gap: Duration) -> Self {
        Self {
            gap,
            next_seq: 1,
            ..Self::default()
        }
    }

    /// Adds `a` to the end. False if the queue is full.
    pub fn push(&mut self, a: Alert) -> (bool, After) {
        if self.waiting.len() >= MAX_QUEUED {
            return (false, After::Nothing);
        }
        self.waiting.push_back(a);
        (true, self.pump())
    }

    /// Starts the next alert if the screen is free.
    fn pump(&mut self) -> After {
        if self.paused || self.in_gap || self.current.is_some() {
            return After::Nothing;
        }
        let Some(mut a) = self.waiting.pop_front() else {
            return After::Nothing;
        };
        a.seq = self.next_seq;
        self.next_seq += 1;
        let after = After::EndIn(a.seq, Duration::from_millis(a.duration_ms));
        self.current = Some((a, Instant::now()));
        after
    }

    /// Clears the screen and starts the gap.
    fn clear(&mut self) -> After {
        if self.current.take().is_none() {
            return After::Nothing;
        }
        self.in_gap = true;
        After::GapFor(self.gap)
    }

    /// Alert `seq`'s time is up (a no-op if it was skipped already).
    pub fn finish(&mut self, seq: u64) -> After {
        match &self.current {
            Some((a, _)) if a.seq == seq => self.clear(),
            _ => After::Nothing,
        }
    }

    pub fn gap_over(&mut self) -> After {
        self.in_gap = false;
        self.pump()
    }

    pub fn skip(&mut self) -> After {
        self.clear()
    }

    pub fn pause(&mut self, paused: bool) -> After {
        self.paused = paused;
        self.pump()
    }

    /// A moderator's removal: hidden events' alerts go, removed messages leave theirs.
    /// Returns whether anything changed, and what to do next.
    pub fn removed(&mut self, r: &Removed) -> (bool, After) {
        let before = self.waiting.len();
        self.waiting.retain(|a| !r.hidden.contains(&a.id));
        let mut changed = self.waiting.len() != before;
        for a in self
            .waiting
            .iter_mut()
            .chain(self.current.as_mut().map(|(a, _)| a))
        {
            if r.messages.contains(&a.id) && a.message.take().is_some() {
                changed = true;
            }
        }
        let after = match &self.current {
            Some((a, _)) if r.hidden.contains(&a.id) => {
                changed = true;
                self.clear()
            }
            _ => After::Nothing,
        };
        (changed, after)
    }

    /// `{paused, queued, current}`, with `current.remaining_ms`.
    pub fn state(&self) -> Value {
        let current = self.current.as_ref().map(|(a, started)| {
            let mut v = serde_json::to_value(a).unwrap_or_default();
            let left = Duration::from_millis(a.duration_ms).saturating_sub(started.elapsed());
            v["remaining_ms"] = (left.as_millis() as u64).into();
            v
        });
        json!({
            "paused": self.paused,
            "queued": self.waiting.len(),
            "current": current,
        })
    }
}

/// The queue and the config it plays by, shared by every client.
pub(crate) struct Alerts {
    pub(crate) config: AlertsConfig,
    /// The event rules as they stand: `config.actions` at start, then whatever the last
    /// edit left ([`crate::event_actions`]).
    pub(crate) rules: std::sync::RwLock<Vec<castwright_core::event_actions::ActionRule>>,
    queue: Mutex<Queue>,
}

impl Alerts {
    pub(crate) fn new(config: AlertsConfig) -> Self {
        let gap = Duration::from_millis(config.gap_ms());
        Self {
            rules: std::sync::RwLock::new(config.actions.clone()),
            config,
            queue: Mutex::new(Queue::new(gap)),
        }
    }

    /// `e`'s alert, if its kind is on (and, unless it's a replay, it meets the minimum).
    fn alert_for(&self, e: &StreamEvent, replay: bool) -> Option<Alert> {
        if !self.config.wants(e, replay) {
            return None;
        }
        let k = self.config.enabled(e.kind)?;
        Some(Alert {
            seq: 0,
            id: e.id,
            kind: e.kind,
            platform: e.platform,
            user: e.user.shown().to_owned(),
            text: render(k.template.as_deref(), e),
            amount: e.amount.clone(),
            message: e.message.clone(),
            sound: k
                .sound
                .as_ref()
                .map(|_| format!("/overlays/sounds/{}", kind_name(e.kind))),
            volume: k.volume(),
            duration_ms: k.duration_ms(),
            replay,
            test: e.test,
        })
    }
}

/// `stream-events.alerts`' parameters.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct ControlParams {
    #[serde(default)]
    pub pause: Option<bool>,
    #[serde(default)]
    pub skip: bool,
}

/// `stream-events.replay`'s parameters.
#[derive(Debug, Deserialize)]
pub(crate) struct ReplayParams {
    pub id: u64,
}

/// Runs `f` after `wait`, on the runtime if there is one.
fn later(wait: Duration, f: impl FnOnce() + Send + 'static) {
    match tokio::runtime::Handle::try_current() {
        Ok(rt) => {
            rt.spawn(async move {
                tokio::time::sleep(wait).await;
                f();
            });
        }
        Err(_) => {
            std::thread::spawn(move || {
                std::thread::sleep(wait);
                f();
            });
        }
    }
}

/// The alert state as `role` may see it: any token but the API token gets the message only
/// if it asked.
pub(crate) fn state_for(state: &Value, role: &Role) -> Value {
    let mut v = state.clone();
    if role.hides_messages()
        && let Some(c) = v.get_mut("current").and_then(Value::as_object_mut)
    {
        c.remove("message");
    }
    v
}

impl AppState {
    /// Changes the queue with `f`, tells everyone if `changed` says so, and sets the timer
    /// the queue asked for.
    fn alerts_do<R>(&self, f: impl FnOnce(&mut Queue) -> (R, bool, After)) -> (R, Value) {
        let (r, changed, after, state) = {
            let mut q = self.alerts.queue.lock().unwrap();
            let (r, changed, after) = f(&mut q);
            (r, changed, after, q.state())
        };
        if changed || after != After::Nothing {
            self.emit("stream.alerts", state.clone());
        }
        self.alerts_schedule(after);
        (r, state)
    }

    /// Sets the timer the queue asked for.
    fn alerts_schedule(&self, after: After) {
        if after == After::Nothing {
            return;
        }
        let wait = match after {
            After::EndIn(_, w) | After::GapFor(w) => w,
            After::Nothing => return,
        };
        let s = self.clone();
        later(wait, move || s.alerts_timer(after));
    }

    /// A timer went off: end the alert it was for, or end the gap.
    fn alerts_timer(&self, fired: After) {
        let (after, state) = {
            let mut q = self.alerts.queue.lock().unwrap();
            let after = match fired {
                After::EndIn(seq, _) => q.finish(seq),
                After::GapFor(_) => q.gap_over(),
                After::Nothing => After::Nothing,
            };
            (after, q.state())
        };
        if after != After::Nothing {
            self.emit("stream.alerts", state);
        }
        self.alerts_schedule(after);
    }

    /// The alert state, for `hello` and `stream-events.alerts` with no params.
    pub(crate) fn alerts_state(&self, role: &Role) -> Value {
        state_for(&self.alerts.queue.lock().unwrap().state(), role)
    }

    /// A new stream event: queue its alert if it makes one.
    pub(crate) fn alert_event(&self, e: &StreamEvent) {
        if let Some(a) = self.alerts.alert_for(e, false) {
            self.alerts_do(|q| {
                let (added, after) = q.push(a);
                ((), added, after)
            });
        }
    }

    /// A removal: pull its alerts.
    pub(crate) fn alerts_removed(&self, r: &Removed) {
        if r.is_empty() {
            return;
        }
        self.alerts_do(|q| {
            let (changed, after) = q.removed(r);
            ((), changed, after)
        });
    }

    /// `stream-events.alerts` {pause?, skip?}.
    pub(crate) fn alerts_control(&self, p: ControlParams) -> Reply {
        let (_, state) = self.alerts_do(|q| {
            let mut changed = false;
            let mut after = After::Nothing;
            if p.skip {
                let a = q.skip();
                changed |= a != After::Nothing;
                after = a;
            }
            if let Some(paused) = p.pause
                && paused != q.paused
            {
                changed = true;
                let a = q.pause(paused);
                if a != After::Nothing {
                    after = a;
                }
            }
            ((), changed, after)
        });
        Ok(state)
    }

    /// `stream-events.replay` {id}: the alert again, nothing else.
    pub(crate) fn alerts_replay(&self, p: ReplayParams) -> Reply {
        let e = {
            let store = self
                .stream_events
                .as_ref()
                .ok_or_else(|| ApiError::not_found("no stream events"))?
                .lock()
                .unwrap();
            store
                .session()
                .and_then(|s| s.events.iter().find(|e| e.id == p.id && !e.hidden))
                .cloned()
                .ok_or_else(|| ApiError::not_found(format!("no event {} in this stream", p.id)))?
        };
        let a = self.alerts.alert_for(&e, true).ok_or_else(|| {
            ApiError::new(
                StatusCode::CONFLICT,
                format!(
                    "`{}` alerts are off: turn the kind on under [alerts.kinds.{}]",
                    kind_name(e.kind),
                    kind_name(e.kind)
                ),
            )
        })?;
        let (added, state) = self.alerts_do(|q| {
            let (added, after) = q.push(a);
            (added, added, after)
        });
        if !added {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                format!("the alert queue is full ({MAX_QUEUED})"),
            ));
        }
        Ok(state)
    }

    /// `GET /overlays/sounds/<kind>`: the sound file the config names for `kind`.
    pub(crate) fn alert_sound(&self, kind: &str) -> Result<(&'static str, Vec<u8>), ApiError> {
        let none = || ApiError::not_found(format!("no alert sound for `{kind}`"));
        let k: Kind = serde_json::from_value(kind.into()).map_err(|_| none())?;
        let path = self
            .alerts
            .config
            .enabled(k)
            .and_then(|c| c.sound.as_ref())
            .ok_or_else(none)?;
        let mime = match path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("ogg" | "oga") => "audio/ogg",
            Some("opus") => "audio/ogg; codecs=opus",
            Some("mp3") => "audio/mpeg",
            Some("wav") => "audio/wav",
            Some("flac") => "audio/flac",
            Some("m4a" | "aac") => "audio/mp4",
            Some("webm") => "audio/webm",
            _ => {
                return Err(ApiError::new(
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    format!("the `{kind}` alert sound isn't an audio file this page can play"),
                ));
            }
        };
        let meta = std::fs::metadata(path).map_err(|_| none())?;
        if meta.len() > MAX_SOUND_BYTES {
            return Err(ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("the `{kind}` alert sound is over 10 MB"),
            ));
        }
        let bytes = std::fs::read(path).map_err(|_| none())?;
        Ok((mime, bytes))
    }
}

/// The biggest sound file served.
const MAX_SOUND_BYTES: u64 = 10 * 1024 * 1024;

#[cfg(test)]
mod tests {
    use super::*;

    fn alert(id: u64) -> Alert {
        Alert {
            seq: 0,
            id,
            kind: Kind::Follow,
            platform: Platform::Twitch,
            user: format!("u{id}"),
            text: format!("u{id} followed"),
            amount: None,
            message: Some("hi".into()),
            sound: None,
            volume: 1.0,
            duration_ms: 5000,
            replay: false,
            test: false,
        }
    }

    fn current(q: &Queue) -> Option<u64> {
        q.state()["current"]["id"].as_u64()
    }

    #[test]
    fn one_at_a_time_with_a_gap_between() {
        let mut q = Queue::new(Duration::from_millis(800));
        let (_, a) = q.push(alert(1));
        assert_eq!(a, After::EndIn(1, Duration::from_millis(5000)));
        assert_eq!(q.push(alert(2)).1, After::Nothing, "never two at once");
        assert_eq!(q.state()["queued"], 1);
        assert_eq!(q.finish(1), After::GapFor(Duration::from_millis(800)));
        assert_eq!(current(&q), None);
        assert_eq!(q.finish(1), After::Nothing, "a late timer does nothing");
        assert_eq!(q.gap_over(), After::EndIn(2, Duration::from_millis(5000)));
        assert_eq!(current(&q), Some(2));
    }

    #[test]
    fn skip_ends_now_and_the_old_timer_is_ignored() {
        let mut q = Queue::new(Duration::ZERO);
        q.push(alert(1));
        q.push(alert(2));
        assert_eq!(q.skip(), After::GapFor(Duration::ZERO));
        assert_eq!(q.gap_over(), After::EndIn(2, Duration::from_millis(5000)));
        assert_eq!(q.finish(1), After::Nothing);
        assert_eq!(current(&q), Some(2));
    }

    #[test]
    fn pause_holds_the_queue_but_lets_the_current_one_finish() {
        let mut q = Queue::new(Duration::ZERO);
        q.push(alert(1));
        q.pause(true);
        q.push(alert(2));
        assert_eq!(current(&q), Some(1));
        q.finish(1);
        assert_eq!(q.gap_over(), After::Nothing);
        assert_eq!(current(&q), None);
        assert_eq!(q.state()["paused"], true);
        assert_eq!(q.pause(false), After::EndIn(2, Duration::from_millis(5000)));
    }

    #[test]
    fn a_removed_users_alerts_never_show() {
        let mut q = Queue::new(Duration::ZERO);
        q.push(alert(1));
        q.push(alert(2));
        q.push(alert(3));
        let (changed, after) = q.removed(&Removed {
            hidden: vec![2],
            messages: vec![3],
        });
        assert!(changed);
        assert_eq!(after, After::Nothing);
        assert_eq!(q.state()["queued"], 1);
        // The one on screen goes too.
        let (_, after) = q.removed(&Removed {
            hidden: vec![1],
            messages: vec![],
        });
        assert_eq!(after, After::GapFor(Duration::ZERO));
        q.gap_over();
        let s = q.state();
        assert_eq!(s["current"]["id"], 3);
        assert!(
            s["current"].get("message").is_none(),
            "its message was removed"
        );
    }

    #[test]
    fn the_queue_is_bounded() {
        let mut q = Queue::new(Duration::ZERO);
        for i in 0..=MAX_QUEUED as u64 {
            q.push(alert(i));
        }
        assert!(!q.push(alert(999)).0);
    }

    #[test]
    fn overlays_get_message_text_only_if_they_asked() {
        let mut q = Queue::new(Duration::ZERO);
        q.push(alert(1));
        let s = q.state();
        assert!(
            state_for(&s, &Role::overlay(false))["current"]
                .get("message")
                .is_none()
        );
        assert_eq!(
            state_for(&s, &Role::overlay(true))["current"]["message"],
            "hi"
        );
        assert_eq!(state_for(&s, &Role::admin())["current"]["message"], "hi");
    }
}
